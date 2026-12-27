use crate::config::EncryptionMode;
use monarr_core::{MonarrError, Result};
use rand::Rng;
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::Semaphore;
use tokio::time::{timeout_at, Instant as TokioInstant};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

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
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const INBOUND_DH_CONCURRENCY_LIMIT: usize = 32;
const OUTBOUND_DH_CONCURRENCY_LIMIT: usize = 32;

/// Fixed-size stack 768-bit unsigned integer (`[u64; 12]`, little-endian limbs) for `#![forbid(unsafe_code)]` DH.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct U768([u64; 12]);

#[derive(Clone, Copy, Debug)]
struct MontParams {
    m: U768,
    m0_inv: u64,
    r_mod_m: U768,
    r2_mod_m: U768,
}

impl MontParams {
    fn for_odd_modulus(m: &U768) -> Self {
        debug_assert!(m.0[0] & 1 == 1, "Montgomery modulus must be odd");
        let m0_inv = mont_inv64(m.0[0]);
        // R = 2^768 mod m. When MSB of m is set (e.g. DH_PRIME_BYTES), 2^768 - m < m directly.
        let r_mod_m = if (m.0[11] & (1u64 << 63)) != 0 {
            U768::ZERO.sub_raw(m)
        } else {
            let mut r = U768::ONE;
            for _ in 0..768 {
                r = r.add_mod(&r, m);
            }
            r
        };
        // Compute R^2 mod m = 2^768 * R mod m using 10 Montgomery squarings/multiplications:
        // p_k represents 2^k * R mod m, and mont_mul(p_a, p_b) = 2^(a+b) * R mod m.
        let p1 = r_mod_m.add_mod(&r_mod_m, m);
        let p2 = mont_mul(&p1, &p1, m, m0_inv);
        let p4 = mont_mul(&p2, &p2, m, m0_inv);
        let p8 = mont_mul(&p4, &p4, m, m0_inv);
        let p16 = mont_mul(&p8, &p8, m, m0_inv);
        let p32 = mont_mul(&p16, &p16, m, m0_inv);
        let p64 = mont_mul(&p32, &p32, m, m0_inv);
        let p128 = mont_mul(&p64, &p64, m, m0_inv);
        let p256 = mont_mul(&p128, &p128, m, m0_inv);
        let p512 = mont_mul(&p256, &p256, m, m0_inv);
        let r2_mod_m = mont_mul(&p512, &p256, m, m0_inv);
        Self {
            m: *m,
            m0_inv,
            r_mod_m,
            r2_mod_m,
        }
    }
}

/// Compute `-m0^{-1} mod 2^64` for odd `m0` via 6 Newton-Raphson iterations.
#[inline]
fn mont_inv64(m0: u64) -> u64 {
    let mut inv = 1u64;
    for _ in 0..6 {
        inv = inv.wrapping_mul(2u64.wrapping_sub(m0.wrapping_mul(inv)));
    }
    inv.wrapping_neg()
}

/// Pure-Rust 12-limb CIOS Montgomery multiplication: computes `a * b * 2^{-768} mod m`
/// for `0 <= a, b < m` and odd 768-bit modulus `m` using `u128` mul-add.
#[inline]
fn mont_mul(a: &U768, b: &U768, m: &U768, m0_inv: u64) -> U768 {
    let mut t = [0u64; 14];
    for i in 0..12 {
        let ai = u128::from(a.0[i]);
        let mut carry = 0u128;
        for (t_slot, &bj) in t[..12].iter_mut().zip(b.0.iter()) {
            let prod = ai * u128::from(bj) + u128::from(*t_slot) + carry;
            *t_slot = prod as u64;
            carry = prod >> 64;
        }
        let sum = u128::from(t[12]) + carry;
        t[12] = sum as u64;
        t[13] = (sum >> 64) as u64;

        let u = u128::from(t[0].wrapping_mul(m0_inv));
        let prod0 = u * u128::from(m.0[0]) + u128::from(t[0]);
        let mut carry = prod0 >> 64;
        for j in 1..12 {
            let prod = u * u128::from(m.0[j]) + u128::from(t[j]) + carry;
            t[j - 1] = prod as u64;
            carry = prod >> 64;
        }
        let sum = u128::from(t[12]) + carry;
        t[11] = sum as u64;
        t[12] = t[13].wrapping_add((sum >> 64) as u64);
        t[13] = 0;
    }

    let res = U768([
        t[0], t[1], t[2], t[3], t[4], t[5], t[6], t[7], t[8], t[9], t[10], t[11],
    ]);
    if t[12] != 0 || res.cmp_val(m) != std::cmp::Ordering::Less {
        res.sub_raw(m)
    } else {
        res
    }
}

fn dh_mont_params() -> &'static MontParams {
    static PARAMS: OnceLock<MontParams> = OnceLock::new();
    PARAMS.get_or_init(|| MontParams::for_odd_modulus(&dh_prime()))
}

fn inbound_dh_semaphore() -> &'static Arc<Semaphore> {
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(Semaphore::new(INBOUND_DH_CONCURRENCY_LIMIT)))
}

fn outbound_dh_semaphore() -> &'static Arc<Semaphore> {
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(Semaphore::new(OUTBOUND_DH_CONCURRENCY_LIMIT)))
}

#[cfg(test)]
fn outbound_dh_thread_log() -> &'static std::sync::Mutex<Vec<(u8, std::thread::ThreadId)>> {
    static LOG: OnceLock<std::sync::Mutex<Vec<(u8, std::thread::ThreadId)>>> = OnceLock::new();
    LOG.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

#[cfg(test)]
fn record_outbound_dh_thread(step: u8) {
    if let Ok(mut g) = outbound_dh_thread_log().lock() {
        g.push((step, std::thread::current().id()));
    }
}

#[cfg(test)]
fn take_outbound_dh_threads() -> Vec<(u8, std::thread::ThreadId)> {
    outbound_dh_thread_log()
        .lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default()
}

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

    fn reduce_once(&self, m: &Self) -> Self {
        let mut v = *self;
        while v.cmp_val(m) != std::cmp::Ordering::Less {
            v = v.sub_raw(m);
        }
        v
    }

    fn mul_mod_bit_by_bit(&self, rhs: &Self, m: &Self) -> Self {
        let mut acc = Self::ZERO;
        let a = self.reduce_once(m);
        for bit in (0..768).rev() {
            acc = acc.add_mod(&acc, m);
            if rhs.bit(bit) {
                acc = acc.add_mod(&a, m);
            }
        }
        acc
    }

    pub fn mul_mod(&self, rhs: &Self, m: &Self) -> Self {
        if m.0[0] & 1 == 1 {
            let dh_params = dh_mont_params();
            let owned;
            let params = if *m == dh_params.m {
                dh_params
            } else {
                owned = MontParams::for_odd_modulus(m);
                &owned
            };
            let a = self.reduce_once(m);
            let b = rhs.reduce_once(m);
            let a_m = mont_mul(&a, &params.r2_mod_m, m, params.m0_inv);
            let b_m = mont_mul(&b, &params.r2_mod_m, m, params.m0_inv);
            let prod_m = mont_mul(&a_m, &b_m, m, params.m0_inv);
            mont_mul(&prod_m, &Self::ONE, m, params.m0_inv)
        } else {
            self.mul_mod_bit_by_bit(rhs, m)
        }
    }

    fn mod_pow_mont(&self, exp_be: &[u8], params: &MontParams) -> Self {
        let base = self.reduce_once(&params.m);
        let base_m = mont_mul(&base, &params.r2_mod_m, &params.m, params.m0_inv);
        let mut result_m = params.r_mod_m;
        let mut started = false;
        for &byte in exp_be {
            for bit in (0..8).rev() {
                if started {
                    result_m = mont_mul(&result_m, &result_m, &params.m, params.m0_inv);
                }
                if ((byte >> bit) & 1) == 1 {
                    if started {
                        result_m = mont_mul(&result_m, &base_m, &params.m, params.m0_inv);
                    } else {
                        result_m = base_m;
                        started = true;
                    }
                }
            }
        }
        mont_mul(&result_m, &Self::ONE, &params.m, params.m0_inv)
    }

    pub fn mod_pow(&self, exp_be: &[u8], m: &Self) -> Self {
        if m.0[0] & 1 == 1 {
            let dh_params = dh_mont_params();
            if *m == dh_params.m {
                return self.mod_pow_mont(exp_be, dh_params);
            }
            let params = MontParams::for_odd_modulus(m);
            return self.mod_pow_mont(exp_be, &params);
        }
        let base = self.reduce_once(m);
        let mut result = Self::ONE;
        for &byte in exp_be {
            for bit in (0..8).rev() {
                result = result.mul_mod_bit_by_bit(&result, m);
                if ((byte >> bit) & 1) == 1 {
                    result = result.mul_mod_bit_by_bit(&base, m);
                }
            }
        }
        result
    }
}

pub fn dh_prime() -> U768 {
    U768::from_be_bytes(&DH_PRIME_BYTES)
}

/// Validate that a peer DH public value `Y` satisfies `2 <= Y <= P - 2`,
/// rejecting degenerate small-subgroup / known-secret values (`0`, `1`, `P - 1`, `>= P`).
pub fn validate_dh_public_key(peer_pub: &[u8; 96]) -> Result<U768> {
    let p = dh_prime();
    let p_minus_2 = p.sub_raw(&U768::TWO);
    let y = U768::from_be_bytes(peer_pub);
    if y.cmp_val(&U768::TWO) == std::cmp::Ordering::Less
        || y.cmp_val(&p_minus_2) == std::cmp::Ordering::Greater
    {
        return Err(MonarrError::Policy(
            "MSE DH public key outside safe range [2, P-2]".into(),
        ));
    }
    Ok(y)
}

pub fn dh_public_from_secret(secret: &[u8; 20]) -> [u8; 96] {
    let params = dh_mont_params();
    U768::TWO.mod_pow_mont(secret, params).to_be_bytes()
}

pub fn dh_shared_secret(peer_pub: &[u8; 96], secret: &[u8; 20]) -> Result<[u8; 96]> {
    let y = validate_dh_public_key(peer_pub)?;
    let params = dh_mont_params();
    Ok(y.mod_pow_mont(secret, params).to_be_bytes())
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
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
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
        discard.zeroize();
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

/// Trait for streams that can be split into disjoint owned read and write halves without `BiLock`.
pub trait SplitStream {
    type ReadHalf;
    type WriteHalf;
    fn split_stream(self) -> (Self::ReadHalf, Self::WriteHalf);
}

impl SplitStream for tokio::net::TcpStream {
    type ReadHalf = tokio::net::tcp::OwnedReadHalf;
    type WriteHalf = tokio::net::tcp::OwnedWriteHalf;

    fn split_stream(self) -> (Self::ReadHalf, Self::WriteHalf) {
        self.into_split()
    }
}

fn poll_mse_read<R: AsyncRead + Unpin>(
    inner: &mut R,
    rx_rc4: &mut Option<Rc4Cipher>,
    initial_rx: &mut Vec<u8>,
    initial_rx_pos: &mut usize,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
) -> Poll<std::io::Result<()>> {
    if *initial_rx_pos < initial_rx.len() {
        let rem = &initial_rx[*initial_rx_pos..];
        let take = rem.len().min(buf.remaining());
        buf.put_slice(&rem[..take]);
        *initial_rx_pos += take;
        if *initial_rx_pos >= initial_rx.len() {
            initial_rx.clear();
            initial_rx.shrink_to_fit();
            *initial_rx_pos = 0;
        }
        return Poll::Ready(Ok(()));
    }

    let before = buf.filled().len();
    let res = Pin::new(inner).poll_read(cx, buf);
    if let Poll::Ready(Ok(())) = &res {
        let after = buf.filled().len();
        if after > before {
            if let Some(rc4) = rx_rc4.as_mut() {
                rc4.apply(&mut buf.filled_mut()[before..after]);
            }
        }
    }
    res
}

fn poll_mse_write<W: AsyncWrite + Unpin>(
    inner: &mut W,
    tx_rc4: &mut Option<Rc4Cipher>,
    tx_buf: &mut Zeroizing<Vec<u8>>,
    tx_pos: &mut usize,
    cx: &mut Context<'_>,
    buf: &[u8],
) -> Poll<std::io::Result<usize>> {
    if tx_rc4.is_none() && *tx_pos >= tx_buf.len() {
        return Pin::new(inner).poll_write(cx, buf);
    }

    while *tx_pos < tx_buf.len() {
        match Pin::new(&mut *inner).poll_write(cx, &tx_buf[*tx_pos..]) {
            Poll::Ready(Ok(0)) => {
                return Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "MSE inner write returned 0",
                )));
            }
            Poll::Ready(Ok(n)) => {
                *tx_pos += n;
                if *tx_pos >= tx_buf.len() {
                    tx_buf.clear();
                    *tx_pos = 0;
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
    tx_buf.clear();
    *tx_pos = 0;
    tx_buf.extend_from_slice(&buf[..take]);
    if let Some(rc4) = tx_rc4.as_mut() {
        rc4.apply(tx_buf.as_mut_slice());
    }

    let mut wrote_any = false;
    while *tx_pos < tx_buf.len() {
        match Pin::new(&mut *inner).poll_write(cx, &tx_buf[*tx_pos..]) {
            Poll::Ready(Ok(0)) => {
                if !wrote_any {
                    tx_buf.clear();
                    *tx_pos = 0;
                    return Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "MSE inner write returned 0",
                    )));
                }
                break;
            }
            Poll::Ready(Ok(n)) => {
                wrote_any = true;
                *tx_pos += n;
                if *tx_pos >= tx_buf.len() {
                    tx_buf.clear();
                    *tx_pos = 0;
                    break;
                }
            }
            Poll::Ready(Err(e)) => {
                tx_buf.clear();
                *tx_pos = 0;
                return Poll::Ready(Err(e));
            }
            Poll::Pending => break,
        }
    }
    Poll::Ready(Ok(take))
}

fn poll_mse_flush<W: AsyncWrite + Unpin>(
    inner: &mut W,
    tx_buf: &mut Zeroizing<Vec<u8>>,
    tx_pos: &mut usize,
    cx: &mut Context<'_>,
) -> Poll<std::io::Result<()>> {
    while *tx_pos < tx_buf.len() {
        match Pin::new(&mut *inner).poll_write(cx, &tx_buf[*tx_pos..]) {
            Poll::Ready(Ok(0)) => {
                return Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "MSE inner flush returned 0",
                )));
            }
            Poll::Ready(Ok(n)) => {
                *tx_pos += n;
                if *tx_pos >= tx_buf.len() {
                    tx_buf.clear();
                    *tx_pos = 0;
                }
            }
            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            Poll::Pending => return Poll::Pending,
        }
    }
    Pin::new(inner).poll_flush(cx)
}

/// Disjoint read half of an `MseStream`, owning only RX cipher state and buffered initial RX bytes.
pub struct MseReadHalf<R> {
    inner: R,
    rx_rc4: Option<Rc4Cipher>,
    initial_rx: Vec<u8>,
    initial_rx_pos: usize,
}

impl<R> MseReadHalf<R> {
    pub fn is_encrypted(&self) -> bool {
        self.rx_rc4.is_some()
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for MseReadHalf<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        poll_mse_read(
            &mut this.inner,
            &mut this.rx_rc4,
            &mut this.initial_rx,
            &mut this.initial_rx_pos,
            cx,
            buf,
        )
    }
}

/// Disjoint write half of an `MseStream`, owning only TX cipher state and buffered ciphertext.
pub struct MseWriteHalf<W> {
    inner: W,
    tx_rc4: Option<Rc4Cipher>,
    tx_buf: Zeroizing<Vec<u8>>,
    tx_pos: usize,
}

impl<W> MseWriteHalf<W> {
    pub fn is_encrypted(&self) -> bool {
        self.tx_rc4.is_some()
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for MseWriteHalf<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = &mut *self;
        poll_mse_write(
            &mut this.inner,
            &mut this.tx_rc4,
            &mut this.tx_buf,
            &mut this.tx_pos,
            cx,
            buf,
        )
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        poll_mse_flush(&mut this.inner, &mut this.tx_buf, &mut this.tx_pos, cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.as_mut().poll_flush(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut self.inner).poll_shutdown(cx),
            other => other,
        }
    }
}

/// Encrypted (or negotiated-plaintext) MSE/PE peer stream wrapper.
pub struct MseStream<S> {
    inner: S,
    rx_rc4: Option<Rc4Cipher>,
    tx_rc4: Option<Rc4Cipher>,
    initial_rx: Vec<u8>,
    initial_rx_pos: usize,
    tx_buf: Zeroizing<Vec<u8>>,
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
            tx_buf: Zeroizing::new(Vec::new()),
            tx_pos: 0,
        }
    }

    pub fn is_encrypted(&self) -> bool {
        self.rx_rc4.is_some() || self.tx_rc4.is_some()
    }

    pub fn inner_ref(&self) -> &S {
        &self.inner
    }

    /// Split into disjoint `MseReadHalf` and `MseWriteHalf` using a custom inner-stream splitter.
    pub fn into_split_with<R, W, F>(self, split_inner: F) -> (MseReadHalf<R>, MseWriteHalf<W>)
    where
        F: FnOnce(S) -> (R, W),
    {
        let (r, w) = split_inner(self.inner);
        (
            MseReadHalf {
                inner: r,
                rx_rc4: self.rx_rc4,
                initial_rx: self.initial_rx,
                initial_rx_pos: self.initial_rx_pos,
            },
            MseWriteHalf {
                inner: w,
                tx_rc4: self.tx_rc4,
                tx_buf: self.tx_buf,
                tx_pos: self.tx_pos,
            },
        )
    }
}

impl<S: SplitStream> MseStream<S> {
    /// Split into disjoint owned `MseReadHalf` and `MseWriteHalf` without `BiLock`.
    pub fn into_split(self) -> (MseReadHalf<S::ReadHalf>, MseWriteHalf<S::WriteHalf>) {
        self.into_split_with(SplitStream::split_stream)
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for MseStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        poll_mse_read(
            &mut this.inner,
            &mut this.rx_rc4,
            &mut this.initial_rx,
            &mut this.initial_rx_pos,
            cx,
            buf,
        )
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for MseStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = &mut *self;
        poll_mse_write(
            &mut this.inner,
            &mut this.tx_rc4,
            &mut this.tx_buf,
            &mut this.tx_pos,
            cx,
            buf,
        )
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        poll_mse_flush(&mut this.inner, &mut this.tx_buf, &mut this.tx_pos, cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.as_mut().poll_flush(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut self.inner).poll_shutdown(cx),
            other => other,
        }
    }
}

fn random_secret_20() -> Zeroizing<[u8; 20]> {
    let mut xa = Zeroizing::new([0u8; 20]);
    rand::rng().fill_bytes(&mut *xa);
    xa
}

fn random_padding(max_len: usize) -> Vec<u8> {
    let len = (rand::rng().next_u32() as usize) % (max_len.min(MAX_PAD_LEN) + 1);
    let mut pad = vec![0u8; len];
    rand::rng().fill_bytes(&mut pad);
    pad
}

async fn write_all_and_flush_by<S: AsyncWrite + Unpin>(
    stream: &mut S,
    buf: &[u8],
    deadline: TokioInstant,
    ctx: &'static str,
) -> Result<()> {
    timeout_at(deadline, async {
        stream.write_all(buf).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| MonarrError::Network(ctx.into()))??;
    Ok(())
}

async fn read_exact_buffered_by<S: AsyncRead + Unpin>(
    stream: &mut S,
    leftover: &mut Vec<u8>,
    dst: &mut [u8],
    deadline: TokioInstant,
    ctx: &'static str,
) -> Result<()> {
    let need = dst.len();
    if leftover.len() >= need {
        dst.copy_from_slice(&leftover[..need]);
        leftover.drain(..need);
        return Ok(());
    }
    let have = leftover.len();
    if have > 0 {
        dst[..have].copy_from_slice(leftover);
        leftover.clear();
    }
    timeout_at(deadline, stream.read_exact(&mut dst[have..]))
        .await
        .map_err(|_| MonarrError::Network(ctx.into()))??;
    Ok(())
}

/// Chunked buffered sync scan enforcing one single deadline and O(L) substring scan.
/// Returns all unread trailing bytes immediately following `needle`.
async fn scan_for_sync_by<S: AsyncRead + Unpin>(
    stream: &mut S,
    needle: &[u8],
    max_scan: usize,
    deadline: TokioInstant,
    timeout_ctx: &'static str,
    missing_ctx: &'static str,
) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; max_scan];
    let mut filled = 0usize;
    let mut scan_from = 0usize;
    loop {
        if filled >= needle.len() {
            if let Some(rel) = buf[scan_from..filled]
                .windows(needle.len())
                .position(|w| w == needle)
            {
                let after = scan_from + rel + needle.len();
                return Ok(buf[after..filled].to_vec());
            }
            scan_from = filled.saturating_sub(needle.len() - 1);
        }
        if filled >= max_scan {
            return Err(MonarrError::Parse(missing_ctx.into()));
        }
        let n = timeout_at(deadline, stream.read(&mut buf[filled..]))
            .await
            .map_err(|_| MonarrError::Network(timeout_ctx.into()))??;
        if n == 0 {
            return Err(MonarrError::Network(format!(
                "{timeout_ctx}: unexpected EOF"
            )));
        }
        filled += n;
    }
}

/// Perform outbound MSE/PE initiator handshake (steps 1-4), returning wrapped `MseStream`.
pub async fn connect_outbound<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    info_hash: [u8; 20],
    mode: EncryptionMode,
) -> Result<MseStream<S>> {
    connect_outbound_with_timeout(stream, info_hash, mode, HANDSHAKE_TIMEOUT).await
}

pub async fn connect_outbound_with_timeout<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    info_hash: [u8; 20],
    mode: EncryptionMode,
    total_timeout: Duration,
) -> Result<MseStream<S>> {
    let deadline = TokioInstant::now() + total_timeout;
    let permit1 = timeout_at(
        deadline,
        Arc::clone(outbound_dh_semaphore()).acquire_owned(),
    )
    .await
    .map_err(|_| MonarrError::Network("MSE outbound DH queue timeout".into()))?
    .map_err(|_| MonarrError::Internal("MSE outbound DH semaphore closed".into()))?;
    let (xa, ya) = timeout_at(
        deadline,
        tokio::task::spawn_blocking(|| {
            #[cfg(test)]
            record_outbound_dh_thread(1);
            let xa = random_secret_20();
            let ya = dh_public_from_secret(&xa);
            (xa, ya)
        }),
    )
    .await
    .map_err(|_| MonarrError::Network("MSE outbound step1 DH compute timeout".into()))?
    .map_err(|e| MonarrError::Internal(format!("MSE outbound step1 DH task failed: {e}")))?;
    drop(permit1);

    let pad_a = random_padding(64);
    let mut step1 = Vec::with_capacity(96 + pad_a.len());
    step1.extend_from_slice(&ya);
    step1.extend_from_slice(&pad_a);
    write_all_and_flush_by(
        &mut stream,
        &step1,
        deadline,
        "MSE outbound step1 write timeout",
    )
    .await?;

    let mut yb = [0u8; 96];
    timeout_at(deadline, stream.read_exact(&mut yb))
        .await
        .map_err(|_| MonarrError::Network("MSE outbound step2 read timeout".into()))??;

    // Validate Yb in O(1) before consuming outbound DH permits or blocking-pool CPU.
    let _ = validate_dh_public_key(&yb)?;

    let permit2 = timeout_at(
        deadline,
        Arc::clone(outbound_dh_semaphore()).acquire_owned(),
    )
    .await
    .map_err(|_| MonarrError::Network("MSE outbound DH queue timeout".into()))?
    .map_err(|_| MonarrError::Internal("MSE outbound DH semaphore closed".into()))?;
    let s_secret = timeout_at(
        deadline,
        tokio::task::spawn_blocking(move || -> Result<Zeroizing<[u8; 96]>> {
            #[cfg(test)]
            record_outbound_dh_thread(2);
            Ok(Zeroizing::new(dh_shared_secret(&yb, &xa)?))
        }),
    )
    .await
    .map_err(|_| MonarrError::Network("MSE outbound step2 DH compute timeout".into()))?
    .map_err(|e| MonarrError::Internal(format!("MSE outbound step2 DH task failed: {e}")))??;
    drop(permit2);

    let req1 = sha1_cat(&[b"req1", &*s_secret]);
    let req2 = sha1_cat(&[b"req2", &info_hash]);
    let req3 = sha1_cat(&[b"req3", &*s_secret]);
    let mut req2_xor_req3 = [0u8; 20];
    for i in 0..20 {
        req2_xor_req3[i] = req2[i] ^ req3[i];
    }

    let key_a = Zeroizing::new(sha1_cat(&[b"keyA", &*s_secret, &info_hash]));
    let key_b = Zeroizing::new(sha1_cat(&[b"keyB", &*s_secret, &info_hash]));
    drop(s_secret);

    let mut tx_rc4 = Rc4Cipher::new_drop1024(&*key_a);
    let mut rx_rc4 = Rc4Cipher::new_drop1024(&*key_b);
    drop(key_a);
    drop(key_b);

    let crypto_provide = match mode {
        EncryptionMode::Require => CRYPTO_RC4,
        _ => CRYPTO_PLAIN | CRYPTO_RC4,
    };
    let pad_c = vec![0u8; (rand::rng().next_u32() as usize) % 32];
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
    write_all_and_flush_by(
        &mut stream,
        &step3,
        deadline,
        "MSE outbound step3 write timeout",
    )
    .await?;

    // Step 4: scan for encrypted VC = E(keyB, 8 zero bytes) under single handshake deadline.
    let mut expected_vc = [0u8; 8];
    let mut probe_rx = rx_rc4.clone();
    probe_rx.apply(&mut expected_vc);

    let mut leftover = scan_for_sync_by(
        &mut stream,
        &expected_vc,
        SYNC_SCAN_LIMIT,
        deadline,
        "MSE outbound step4 read timeout",
        "MSE responder VC sync not found",
    )
    .await?;
    // Advance rx_rc4 past VC (8 bytes).
    let mut vc_dec = [0u8; 8];
    rx_rc4.apply(&mut vc_dec);

    let mut hdr = [0u8; 6];
    read_exact_buffered_by(
        &mut stream,
        &mut leftover,
        &mut hdr,
        deadline,
        "MSE outbound header read timeout",
    )
    .await?;
    rx_rc4.apply(&mut hdr);
    let crypto_select = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let pad_d_len = u16::from_be_bytes([hdr[4], hdr[5]]) as usize;
    if pad_d_len > MAX_PAD_LEN {
        return Err(MonarrError::Parse("MSE PadD exceeds 512 bytes".into()));
    }
    let mut pad_d = vec![0u8; pad_d_len];
    if pad_d_len > 0 {
        read_exact_buffered_by(
            &mut stream,
            &mut leftover,
            &mut pad_d,
            deadline,
            "MSE outbound PadD read timeout",
        )
        .await?;
        rx_rc4.apply(&mut pad_d);
    }

    match crypto_select {
        CRYPTO_RC4 => {
            // Decrypt any post-PadD stream bytes already pulled in by chunked sync read.
            if !leftover.is_empty() {
                rx_rc4.apply(&mut leftover);
            }
            Ok(MseStream::new(stream, Some(rx_rc4), Some(tx_rc4), leftover))
        }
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
    stream: S,
    prefix: &[u8],
    req2_to_hash: &HashMap<[u8; 20], [u8; 20]>,
    mode: EncryptionMode,
) -> Result<(MseStream<S>, [u8; 20])> {
    accept_inbound_with_timeout(stream, prefix, req2_to_hash, mode, HANDSHAKE_TIMEOUT).await
}

pub async fn accept_inbound_with_timeout<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    prefix: &[u8],
    req2_to_hash: &HashMap<[u8; 20], [u8; 20]>,
    mode: EncryptionMode,
    total_timeout: Duration,
) -> Result<(MseStream<S>, [u8; 20])> {
    if mode == EncryptionMode::Disabled {
        return Err(MonarrError::Policy(
            "MSE inbound rejected under EncryptionMode::Disabled".into(),
        ));
    }
    if prefix.len() > 96 {
        return Err(MonarrError::Parse("MSE inbound prefix > 96".into()));
    }
    let deadline = TokioInstant::now() + total_timeout;

    let mut ya = [0u8; 96];
    ya[..prefix.len()].copy_from_slice(prefix);
    if prefix.len() < 96 {
        timeout_at(deadline, stream.read_exact(&mut ya[prefix.len()..]))
            .await
            .map_err(|_| MonarrError::Network("MSE inbound Ya read timeout".into()))??;
    }

    // Validate Ya in O(1) before consuming DH concurrency permits or CPU.
    let _ = validate_dh_public_key(&ya)?;

    let permit = timeout_at(deadline, Arc::clone(inbound_dh_semaphore()).acquire_owned())
        .await
        .map_err(|_| MonarrError::Network("MSE inbound DH queue timeout".into()))?
        .map_err(|_| MonarrError::Internal("MSE inbound DH semaphore closed".into()))?;

    let (yb, s_secret) = timeout_at(
        deadline,
        tokio::task::spawn_blocking(move || -> Result<([u8; 96], Zeroizing<[u8; 96]>)> {
            let xb = random_secret_20();
            let yb = dh_public_from_secret(&xb);
            let s = Zeroizing::new(dh_shared_secret(&ya, &xb)?);
            Ok((yb, s))
        }),
    )
    .await
    .map_err(|_| MonarrError::Network("MSE inbound DH compute timeout".into()))?
    .map_err(|e| MonarrError::Internal(format!("MSE inbound DH task failed: {e}")))??;
    drop(permit);

    let pad_b = random_padding(64);
    let mut step2 = Vec::with_capacity(96 + pad_b.len());
    step2.extend_from_slice(&yb);
    step2.extend_from_slice(&pad_b);
    write_all_and_flush_by(
        &mut stream,
        &step2,
        deadline,
        "MSE inbound step2 write timeout",
    )
    .await?;

    let req1 = sha1_cat(&[b"req1", &*s_secret]);
    let req3 = sha1_cat(&[b"req3", &*s_secret]);

    // Step 3: chunked scan for req1 in stream (skipping PadA up to 512 bytes) under single deadline.
    let mut rest = scan_for_sync_by(
        &mut stream,
        &req1,
        SYNC_SCAN_LIMIT,
        deadline,
        "MSE inbound req1 read timeout",
        "MSE initiator req1 not found",
    )
    .await?;

    let mut xor_buf = [0u8; 20];
    read_exact_buffered_by(
        &mut stream,
        &mut rest,
        &mut xor_buf,
        deadline,
        "MSE inbound req2 read timeout",
    )
    .await?;

    let mut req2 = [0u8; 20];
    for i in 0..20 {
        req2[i] = xor_buf[i] ^ req3[i];
    }
    let Some(&info_hash) = req2_to_hash.get(&req2) else {
        return Err(MonarrError::NotFound(
            "MSE inbound unknown info_hash".into(),
        ));
    };

    let key_a = Zeroizing::new(sha1_cat(&[b"keyA", &*s_secret, &info_hash]));
    let key_b = Zeroizing::new(sha1_cat(&[b"keyB", &*s_secret, &info_hash]));
    drop(s_secret);

    let mut rx_rc4 = Rc4Cipher::new_drop1024(&*key_a);
    let mut tx_rc4 = Rc4Cipher::new_drop1024(&*key_b);
    drop(key_a);
    drop(key_b);

    let mut vc_prov_pad = [0u8; 14];
    read_exact_buffered_by(
        &mut stream,
        &mut rest,
        &mut vc_prov_pad,
        deadline,
        "MSE inbound VC read timeout",
    )
    .await?;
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
    read_exact_buffered_by(
        &mut stream,
        &mut rest,
        &mut pad_c_and_ia_len,
        deadline,
        "MSE inbound PadC read timeout",
    )
    .await?;
    rx_rc4.apply(&mut pad_c_and_ia_len);
    let ia_len =
        u16::from_be_bytes([pad_c_and_ia_len[pad_c_len], pad_c_and_ia_len[pad_c_len + 1]]) as usize;
    if ia_len > 16 * 1024 {
        return Err(MonarrError::Parse("MSE IA exceeds 16 KiB".into()));
    }
    let mut ia_buf = vec![0u8; ia_len];
    if ia_len > 0 {
        read_exact_buffered_by(
            &mut stream,
            &mut rest,
            &mut ia_buf,
            deadline,
            "MSE inbound IA read timeout",
        )
        .await?;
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

    let pad_d = vec![0u8; (rand::rng().next_u32() as usize) % 32];
    let mut step4 = Vec::with_capacity(14 + pad_d.len());
    step4.extend_from_slice(&[0u8; 8]); // VC
    step4.extend_from_slice(&selected.to_be_bytes());
    step4.extend_from_slice(&(pad_d.len() as u16).to_be_bytes());
    step4.extend_from_slice(&pad_d);
    tx_rc4.apply(&mut step4);
    write_all_and_flush_by(
        &mut stream,
        &step4,
        deadline,
        "MSE inbound step4 write timeout",
    )
    .await?;

    if selected == CRYPTO_RC4 {
        if !rest.is_empty() {
            rx_rc4.apply(&mut rest);
        }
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
    use std::time::Instant;
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};

    fn reference_mod_pow_bit_by_bit(base: &U768, exp_be: &[u8], m: &U768) -> U768 {
        let b = base.reduce_once(m);
        let mut result = U768::ONE;
        for &byte in exp_be {
            for bit in (0..8).rev() {
                result = result.mul_mod_bit_by_bit(&result, m);
                if ((byte >> bit) & 1) == 1 {
                    result = result.mul_mod_bit_by_bit(&b, m);
                }
            }
        }
        result
    }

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
        assert_eq!(
            dh_shared_secret(&yb, &xa).unwrap(),
            dh_shared_secret(&ya, &xb).unwrap()
        );
    }

    #[test]
    fn montgomery_mod_pow_matches_reference_and_completes_under_1ms() {
        let p = dh_prime();
        let xa = [
            0x91, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE,
            0xFF, 0x10, 0x21, 0x32, 0x43, 0x54,
        ];
        let xb = [
            0xFE, 0xDC, 0xBA, 0x98, 0x76, 0x54, 0x32, 0x10, 0x0F, 0x1E, 0x2D, 0x3C, 0x4B, 0x5A,
            0x69, 0x78, 0x87, 0x96, 0xA5, 0xB4,
        ];

        // Cross-check Montgomery mod_pow against bit-by-bit reference.
        let ref_ya = reference_mod_pow_bit_by_bit(&U768::TWO, &xa, &p).to_be_bytes();
        let mont_ya = dh_public_from_secret(&xa);
        assert_eq!(
            mont_ya, ref_ya,
            "Montgomery 2^xa mod P must match reference"
        );

        let ref_yb = reference_mod_pow_bit_by_bit(&U768::TWO, &xb, &p).to_be_bytes();
        let mont_yb = dh_public_from_secret(&xb);
        assert_eq!(
            mont_yb, ref_yb,
            "Montgomery 2^xb mod P must match reference"
        );

        let ref_s =
            reference_mod_pow_bit_by_bit(&U768::from_be_bytes(&ref_yb), &xa, &p).to_be_bytes();
        let mont_s = dh_shared_secret(&mont_yb, &xa).unwrap();
        assert_eq!(mont_s, ref_s, "Montgomery Yb^xa mod P must match reference");

        // Warm OnceLock then measure combined DH public + shared secret latency.
        let _ = dh_mont_params();
        let iters = 10u32;
        let t0 = Instant::now();
        for _ in 0..iters {
            let pub_k = dh_public_from_secret(&xa);
            let _shared = dh_shared_secret(&pub_k, &xb).unwrap();
        }
        let avg_us = t0.elapsed().as_micros() / u128::from(iters);
        // Debug builds without --release are ~5-10x slower than opt-level=3; in release < 200us,
        // even in debug CI12-limb CIOS must stay well under 25ms (and in release < 1ms).
        #[cfg(not(debug_assertions))]
        assert!(
            avg_us < 1_000,
            "Montgomery DH (pub + shared) must be < 1ms, got {avg_us}us"
        );
        #[cfg(debug_assertions)]
        assert!(
            avg_us < 25_000,
            "Montgomery DH (debug build) unexpectedly slow: {avg_us}us"
        );
    }

    #[test]
    fn dh_shared_secret_rejects_degenerate_public_keys() {
        let secret = [0x5Au8; 20];
        let p = dh_prime();
        let zero = U768::ZERO.to_be_bytes();
        let one = U768::ONE.to_be_bytes();
        let p_minus_1 = p.sub_raw(&U768::ONE).to_be_bytes();
        let p_bytes = p.to_be_bytes();
        let p_plus_1 = p.add_raw(&U768::ONE).0.to_be_bytes();

        assert!(dh_shared_secret(&zero, &secret).is_err(), "Y=0 must fail");
        assert!(dh_shared_secret(&one, &secret).is_err(), "Y=1 must fail");
        assert!(
            dh_shared_secret(&p_minus_1, &secret).is_err(),
            "Y=P-1 must fail"
        );
        assert!(
            dh_shared_secret(&p_bytes, &secret).is_err(),
            "Y=P must fail"
        );
        assert!(
            dh_shared_secret(&p_plus_1, &secret).is_err(),
            "Y=P+1 must fail"
        );

        let two = U768::TWO.to_be_bytes();
        let p_minus_2 = p.sub_raw(&U768::TWO).to_be_bytes();
        assert!(dh_shared_secret(&two, &secret).is_ok(), "Y=2 must succeed");
        assert!(
            dh_shared_secret(&p_minus_2, &secret).is_ok(),
            "Y=P-2 must succeed"
        );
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

    #[tokio::test]
    async fn mse_slowloris_trickle_aborts_at_single_handshake_deadline() {
        assert_eq!(HANDSHAKE_TIMEOUT, Duration::from_secs(5));
        let (mut attacker, mut server_io) = duplex(4096);
        let info_hash = [0x11u8; 20];
        let mut map = HashMap::new();
        map.insert(compute_req2(&info_hash), info_hash);

        let xa = [0x33u8; 20];
        let ya = dh_public_from_secret(&xa);
        attacker.write_all(&ya).await.unwrap();

        let trickle = tokio::spawn(async move {
            // Read Yb so server doesn't block writing step2.
            let mut yb_buf = [0u8; 96];
            let _ = attacker.read_exact(&mut yb_buf).await;
            // Trickle 1 garbage byte every 50ms (would keep a per-byte 350ms timeout alive for >30s).
            for _ in 0..40 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                if attacker.write_all(&[0xAA]).await.is_err() {
                    break;
                }
            }
        });

        let start = TokioInstant::now();
        let mut prefix = [0u8; 20];
        server_io.read_exact(&mut prefix).await.unwrap();
        let res = accept_inbound_with_timeout(
            server_io,
            &prefix,
            &map,
            EncryptionMode::Require,
            Duration::from_millis(350),
        )
        .await;
        let elapsed = start.elapsed();

        assert!(res.is_err(), "slowloris trickle must time out");
        assert!(
            elapsed < Duration::from_secs(1),
            "single handshake deadline must abort slowloris promptly, took {elapsed:?}"
        );
        trickle.abort();
    }

    struct ZeroReturnWriter;

    impl AsyncWrite for ZeroReturnWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(0))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn mse_stream_poll_write_zero_returns_write_zero_error() {
        let tx = Rc4Cipher::new_drop1024(b"write-zero-test-key");
        let mut stream = MseStream::new(ZeroReturnWriter, None, Some(tx), Vec::new());
        let err = stream.write(b"payload").await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WriteZero);
    }

    #[tokio::test]
    async fn mse_stream_into_split_supports_concurrent_bidirectional_io() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let info_hash = [0x77u8; 20];
        let mut map = HashMap::new();
        map.insert(compute_req2(&info_hash), info_hash);

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut prefix = [0u8; 20];
            sock.read_exact(&mut prefix).await.unwrap();
            let (mse, matched) = accept_inbound(sock, &prefix, &map, EncryptionMode::Require)
                .await
                .unwrap();
            assert_eq!(matched, info_hash);
            let (mut rh, mut wh) = mse.into_split();
            let r_task = tokio::spawn(async move {
                let mut buf = vec![0u8; 32_768];
                rh.read_exact(&mut buf).await.unwrap();
                buf
            });
            let w_payload: Vec<u8> = (0..32_768).map(|i| ((i * 7) % 251) as u8).collect();
            wh.write_all(&w_payload).await.unwrap();
            wh.flush().await.unwrap();
            let got = r_task.await.unwrap();
            assert_eq!(
                got,
                (0..32_768)
                    .map(|i| ((i * 3) % 251) as u8)
                    .collect::<Vec<_>>()
            );
        });

        let sock = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mse = connect_outbound(sock, info_hash, EncryptionMode::Require)
            .await
            .unwrap();
        let (mut rh, mut wh) = mse.into_split();
        let w_payload: Vec<u8> = (0..32_768).map(|i| ((i * 3) % 251) as u8).collect();
        let r_task = tokio::spawn(async move {
            let mut buf = vec![0u8; 32_768];
            rh.read_exact(&mut buf).await.unwrap();
            buf
        });
        wh.write_all(&w_payload).await.unwrap();
        wh.flush().await.unwrap();
        let got = r_task.await.unwrap();
        assert_eq!(
            got,
            (0..32_768)
                .map(|i| ((i * 7) % 251) as u8)
                .collect::<Vec<_>>()
        );
        srv.await.unwrap();
    }

    #[test]
    fn outbound_mse_dh_offloads_off_async_worker() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let worker_tid = std::thread::current().id();
            let _ = take_outbound_dh_threads();

            // Exhaust all INBOUND_DH_CONCURRENCY_LIMIT permits to verify outbound DH uses
            // its own isolated OUTBOUND_DH_SEMAPHORE and is never starved by inbound floods.
            let mut held_inbound = Vec::with_capacity(INBOUND_DH_CONCURRENCY_LIMIT);
            for _ in 0..INBOUND_DH_CONCURRENCY_LIMIT {
                held_inbound.push(
                    Arc::clone(inbound_dh_semaphore())
                        .try_acquire_owned()
                        .expect("inbound permit available"),
                );
            }

            let info_hash = [0x42u8; 20];
            let (a, mut b) = tokio::io::duplex(4096);

            let responder = tokio::spawn(async move {
                let mut ya = [0u8; 96];
                b.read_exact(&mut ya).await.unwrap();
                let _ = validate_dh_public_key(&ya).unwrap();

                let xb = random_secret_20();
                let yb = dh_public_from_secret(&xb);
                let s_secret = Zeroizing::new(dh_shared_secret(&ya, &xb).unwrap());

                b.write_all(&yb).await.unwrap();
                b.flush().await.unwrap();

                let req1 = sha1_cat(&[b"req1", &*s_secret]);
                let req2 = sha1_cat(&[b"req2", &info_hash]);
                let req3 = sha1_cat(&[b"req3", &*s_secret]);
                let deadline = TokioInstant::now() + Duration::from_secs(3);
                let mut rest = scan_for_sync_by(
                    &mut b,
                    &req1,
                    SYNC_SCAN_LIMIT,
                    deadline,
                    "step3 timeout",
                    "req1 missing",
                )
                .await
                .unwrap();
                let mut xor_buf = [0u8; 20];
                read_exact_buffered_by(&mut b, &mut rest, &mut xor_buf, deadline, "xor timeout")
                    .await
                    .unwrap();
                let mut got_req2 = [0u8; 20];
                for i in 0..20 {
                    got_req2[i] = xor_buf[i] ^ req3[i];
                }
                assert_eq!(got_req2, req2);

                let key_a = Zeroizing::new(sha1_cat(&[b"keyA", &*s_secret, &info_hash]));
                let key_b = Zeroizing::new(sha1_cat(&[b"keyB", &*s_secret, &info_hash]));
                let mut rx_rc4 = Rc4Cipher::new_drop1024(&*key_a);
                let mut tx_rc4 = Rc4Cipher::new_drop1024(&*key_b);

                let mut enc_hdr = [0u8; 14];
                read_exact_buffered_by(&mut b, &mut rest, &mut enc_hdr, deadline, "hdr timeout")
                    .await
                    .unwrap();
                rx_rc4.apply(&mut enc_hdr);
                assert_eq!(&enc_hdr[..8], &[0u8; 8]);
                let pad_c_len = u16::from_be_bytes([enc_hdr[12], enc_hdr[13]]) as usize;
                let mut pad_c = vec![0u8; pad_c_len + 2];
                read_exact_buffered_by(&mut b, &mut rest, &mut pad_c, deadline, "pad_c timeout")
                    .await
                    .unwrap();
                rx_rc4.apply(&mut pad_c);

                let mut resp = Vec::with_capacity(14);
                resp.extend_from_slice(&[0u8; 8]);
                resp.extend_from_slice(&CRYPTO_RC4.to_be_bytes());
                resp.extend_from_slice(&0u16.to_be_bytes());
                tx_rc4.apply(&mut resp);
                b.write_all(&resp).await.unwrap();
                b.flush().await.unwrap();
                b
            });

            let stream = connect_outbound_with_timeout(
                a,
                info_hash,
                EncryptionMode::Require,
                Duration::from_secs(3),
            )
            .await
            .expect("outbound MSE must succeed even when inbound DH semaphore is saturated");
            assert!(stream.is_encrypted());
            let _ = responder.await.unwrap();
            drop(held_inbound);

            let recorded = take_outbound_dh_threads();
            assert!(
                recorded.iter().any(|(step, tid)| *step == 1 && *tid != worker_tid),
                "step-1 DH must run on blocking pool, not current_thread Tokio worker: {recorded:?}"
            );
            assert!(
                recorded.iter().any(|(step, tid)| *step == 2 && *tid != worker_tid),
                "step-2 DH must run on blocking pool, not current_thread Tokio worker: {recorded:?}"
            );
        });
    }
}
