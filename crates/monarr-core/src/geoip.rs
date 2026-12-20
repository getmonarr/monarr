use crate::error::{MonarrError, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
#[cfg(not(unix))]
use std::io::{Read, Seek, SeekFrom};
use std::net::IpAddr;
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

const METADATA_MARKER: &[u8] = b"\xab\xcd\xefMaxMind.com";
const DATA_SECTION_SEPARATOR_LEN: usize = 16;
const MAX_CACHE_ENTRIES: usize = 16_384;
const MAX_DECODE_DEPTH: usize = 32;
const MAX_MMDB_DECODE_NODES: usize = 4_096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GeoPrecision {
    City,
    CountryCentroid,
    Private,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeoLocation {
    pub lat: f32,
    pub lon: f32,
    pub country_code: Option<String>,
    pub country_name: Option<String>,
    pub city: Option<String>,
    pub subdivision: Option<String>,
    pub area_label: String,
    pub geo_key: String,
    pub asn: Option<u32>,
    pub asn_org: Option<String>,
    pub precision: GeoPrecision,
}

impl GeoLocation {
    pub fn private_node() -> Self {
        Self {
            lat: 0.0,
            lon: 0.0,
            country_code: None,
            country_name: None,
            city: None,
            subdivision: None,
            area_label: "Local / Private Network".to_string(),
            geo_key: "PRIVATE".to_string(),
            asn: None,
            asn_org: None,
            precision: GeoPrecision::Private,
        }
    }

    pub fn unknown_node() -> Self {
        Self {
            lat: 0.0,
            lon: 0.0,
            country_code: None,
            country_name: None,
            city: None,
            subdivision: None,
            area_label: "Unmapped Region".to_string(),
            geo_key: "UNKNOWN".to_string(),
            asn: None,
            asn_org: None,
            precision: GeoPrecision::Unknown,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MmdbMetadata {
    pub node_count: u32,
    pub record_size: u16,
    pub ip_version: u16,
    pub database_type: String,
    pub build_epoch: u64,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
enum MmdbValue {
    Utf8String(String),
    Double(f64),
    Float(f32),
    Uint(u64),
    Uint128(u128),
    Int32(i32),
    Bool(bool),
    Bytes(Vec<u8>),
    Map(Vec<(String, MmdbValue)>),
    Array(Vec<MmdbValue>),
}

impl MmdbValue {
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Utf8String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Double(v) => Some(*v),
            Self::Float(v) => Some(*v as f64),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Uint(v) => Some(*v),
            Self::Int32(v) if *v >= 0 => Some(*v as u64),
            _ => None,
        }
    }

    fn as_map(&self) -> Option<&[(String, MmdbValue)]> {
        match self {
            Self::Map(m) => Some(m.as_slice()),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[MmdbValue]> {
        match self {
            Self::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }

    fn get(&self, key: &str) -> Option<&MmdbValue> {
        self.as_map()?
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }
}

const MAX_MMDB_VALUE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug)]
enum MmdbBacking {
    Memory(Vec<u8>),
    #[cfg(unix)]
    File {
        file: std::fs::File,
        len: usize,
    },
    #[cfg(not(unix))]
    File {
        file: Mutex<std::fs::File>,
        len: usize,
    },
}

impl MmdbBacking {
    fn len(&self) -> usize {
        match self {
            Self::Memory(v) => v.len(),
            Self::File { len, .. } => *len,
        }
    }

    fn read_exact_at(&self, start: usize, dst: &mut [u8]) -> Result<()> {
        let end = start
            .checked_add(dst.len())
            .ok_or_else(|| MonarrError::Config("MMDB integer overflow".into()))?;
        if end > self.len() {
            return Err(MonarrError::Config("MMDB unexpected EOF".into()));
        }
        if dst.is_empty() {
            return Ok(());
        }
        match self {
            Self::Memory(v) => {
                dst.copy_from_slice(&v[start..end]);
                Ok(())
            }
            #[cfg(unix)]
            Self::File { file, .. } => file
                .read_exact_at(dst, start as u64)
                .map_err(|e| MonarrError::Config(format!("MMDB file read failed: {e}"))),
            #[cfg(not(unix))]
            Self::File { file, .. } => {
                let mut guard = file.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .seek(SeekFrom::Start(start as u64))
                    .and_then(|_| guard.read_exact(dst))
                    .map_err(|e| MonarrError::Config(format!("MMDB file read failed: {e}")))
            }
        }
    }

    fn read_u8_at(&self, pos: usize) -> Result<u8> {
        let mut b = [0u8; 1];
        self.read_exact_at(pos, &mut b)?;
        Ok(b[0])
    }

    fn read_vec_at(&self, start: usize, len: usize) -> Result<Vec<u8>> {
        if len > MAX_MMDB_VALUE_BYTES {
            return Err(MonarrError::Config(
                "MMDB value length exceeds 4 MB safety limit".into(),
            ));
        }
        let mut buf = vec![0u8; len];
        self.read_exact_at(start, &mut buf)?;
        Ok(buf)
    }
}

/// Pure-safe-Rust MaxMind DB v2 reader (`#[forbid(unsafe_code)]` compliant).
pub struct MmdbReader {
    data: MmdbBacking,
    metadata: MmdbMetadata,
    tree_size: usize,
    data_start: usize,
    ipv4_start_node: u32,
}

impl std::fmt::Debug for MmdbReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MmdbReader")
            .field("metadata", &self.metadata)
            .field("bytes", &self.data.len())
            .finish()
    }
}

impl MmdbReader {
    pub fn from_file(path: &Path) -> Result<Self> {
        let file = std::fs::File::open(path).map_err(|e| {
            MonarrError::Config(format!("failed to open MMDB '{}': {e}", path.display()))
        })?;
        let len_u64 = file
            .metadata()
            .map_err(|e| {
                MonarrError::Config(format!("failed to stat MMDB '{}': {e}", path.display()))
            })?
            .len();
        let len = usize::try_from(len_u64)
            .map_err(|_| MonarrError::Config("MMDB file too large for address space".into()))?;
        #[cfg(unix)]
        let backing = MmdbBacking::File { file, len };
        #[cfg(not(unix))]
        let backing = MmdbBacking::File {
            file: Mutex::new(file),
            len,
        };
        Self::from_backing(backing)
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self> {
        Self::from_backing(MmdbBacking::Memory(bytes))
    }

    fn from_backing(data: MmdbBacking) -> Result<Self> {
        let total_len = data.len();
        let tail_start = total_len.saturating_sub(128 * 1024);
        let tail_len = total_len - tail_start;
        let tail = data.read_vec_at(tail_start, tail_len)?;
        let rel_pos = tail
            .windows(METADATA_MARKER.len())
            .rposition(|w| w == METADATA_MARKER)
            .ok_or_else(|| {
                MonarrError::Config("invalid MMDB file: MaxMind metadata marker not found".into())
            })?;
        let meta_offset = tail_start
            .checked_add(rel_pos)
            .and_then(|v| v.checked_add(METADATA_MARKER.len()))
            .ok_or_else(|| MonarrError::Config("MMDB metadata offset overflow".into()))?;
        let mut meta_budget = MAX_MMDB_DECODE_NODES;
        let (meta_val, _) =
            decode_data_value(&data, meta_offset, meta_offset, 0, &mut meta_budget)?;

        let node_count = meta_val
            .get("node_count")
            .and_then(MmdbValue::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| {
                MonarrError::Config("invalid MMDB metadata: missing node_count".into())
            })?;
        let record_size = meta_val
            .get("record_size")
            .and_then(MmdbValue::as_u64)
            .and_then(|v| u16::try_from(v).ok())
            .ok_or_else(|| {
                MonarrError::Config("invalid MMDB metadata: missing record_size".into())
            })?;
        if !matches!(record_size, 24 | 28 | 32) {
            return Err(MonarrError::Config(format!(
                "unsupported MMDB record_size: {record_size}"
            )));
        }
        let ip_version = meta_val
            .get("ip_version")
            .and_then(MmdbValue::as_u64)
            .and_then(|v| u16::try_from(v).ok())
            .unwrap_or(6);
        let database_type = meta_val
            .get("database_type")
            .and_then(MmdbValue::as_str)
            .unwrap_or("Unknown")
            .to_string();
        let build_epoch = meta_val
            .get("build_epoch")
            .and_then(MmdbValue::as_u64)
            .unwrap_or(0);

        let node_byte_size = (record_size as usize)
            .checked_mul(2)
            .map(|v| v / 8)
            .ok_or_else(|| MonarrError::Config("MMDB node size overflow".into()))?;
        let tree_size = (node_count as usize)
            .checked_mul(node_byte_size)
            .ok_or_else(|| MonarrError::Config("MMDB search tree size overflow".into()))?;
        let data_start = tree_size
            .checked_add(DATA_SECTION_SEPARATOR_LEN)
            .ok_or_else(|| MonarrError::Config("MMDB data section offset overflow".into()))?;
        if data_start > meta_offset {
            return Err(MonarrError::Config(
                "invalid MMDB file: search tree exceeds metadata offset".into(),
            ));
        }

        let mut reader = Self {
            data,
            metadata: MmdbMetadata {
                node_count,
                record_size,
                ip_version,
                database_type,
                build_epoch,
            },
            tree_size,
            data_start,
            ipv4_start_node: 0,
        };
        reader.ipv4_start_node = reader.compute_ipv4_start_node()?;
        Ok(reader)
    }

    pub fn metadata(&self) -> &MmdbMetadata {
        &self.metadata
    }

    fn compute_ipv4_start_node(&self) -> Result<u32> {
        if self.metadata.ip_version == 4 || self.metadata.node_count == 0 {
            return Ok(0);
        }
        let mut node = 0u32;
        for _ in 0..96 {
            if node >= self.metadata.node_count {
                return Ok(node);
            }
            node = self.read_node_record(node, 0)?;
        }
        Ok(node)
    }

    fn read_node_record(&self, node: u32, bit: u8) -> Result<u32> {
        let rs = self.metadata.record_size as usize;
        let node_size = (rs * 2) / 8;
        let base = (node as usize)
            .checked_mul(node_size)
            .ok_or_else(|| MonarrError::Config("MMDB node index overflow".into()))?;
        let end = base
            .checked_add(node_size)
            .ok_or_else(|| MonarrError::Config("MMDB node index overflow".into()))?;
        if end > self.tree_size || node_size > 8 {
            return Err(MonarrError::Config("MMDB node index out of bounds".into()));
        }
        let mut b = [0u8; 8];
        self.data.read_exact_at(base, &mut b[..node_size])?;
        let val = match self.metadata.record_size {
            24 => {
                let off = if bit == 0 { 0 } else { 3 };
                ((b[off] as u32) << 16) | ((b[off + 1] as u32) << 8) | (b[off + 2] as u32)
            }
            28 => {
                if bit == 0 {
                    let hi = ((b[3] & 0xF0) as u32) << 20;
                    hi | ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | (b[2] as u32)
                } else {
                    let hi = ((b[3] & 0x0F) as u32) << 24;
                    hi | ((b[4] as u32) << 16) | ((b[5] as u32) << 8) | (b[6] as u32)
                }
            }
            32 => {
                let off = if bit == 0 { 0 } else { 4 };
                u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
            }
            _ => unreachable!(),
        };
        Ok(val)
    }

    fn lookup_raw(&self, ip: IpAddr) -> Result<Option<MmdbValue>> {
        if self.metadata.node_count == 0 {
            return Ok(None);
        }
        let (bits, bit_len, start_node): (u128, usize, u32) = match ip {
            IpAddr::V4(v4) => {
                let n = u32::from_be_bytes(v4.octets()) as u128;
                (n, 32, self.ipv4_start_node)
            }
            IpAddr::V6(v6) => {
                if self.metadata.ip_version == 4 {
                    if let Some(v4) = v6.to_ipv4_mapped() {
                        (u32::from_be_bytes(v4.octets()) as u128, 32, 0)
                    } else {
                        return Ok(None);
                    }
                } else {
                    (u128::from_be_bytes(v6.octets()), 128, 0)
                }
            }
        };

        let mut node = start_node;
        for shift in (0..bit_len).rev() {
            if node >= self.metadata.node_count {
                break;
            }
            let bit = ((bits >> shift) & 1) as u8;
            node = self.read_node_record(node, bit)?;
        }

        if node == self.metadata.node_count {
            return Ok(None);
        }
        if node > self.metadata.node_count {
            let offset = (node - self.metadata.node_count)
                .checked_sub(DATA_SECTION_SEPARATOR_LEN as u32)
                .ok_or_else(|| {
                    MonarrError::Config("MMDB data pointer falls inside separator".into())
                })? as usize;
            let abs = self
                .data_start
                .checked_add(offset)
                .ok_or_else(|| MonarrError::Config("MMDB data pointer overflow".into()))?;
            if abs >= self.data.len() {
                return Ok(None);
            }
            let mut budget = MAX_MMDB_DECODE_NODES;
            let (val, _) = decode_data_value(&self.data, self.data_start, abs, 0, &mut budget)?;
            return Ok(Some(val));
        }
        Ok(None)
    }
}

fn decode_data_value(
    src: &MmdbBacking,
    data_start: usize,
    pos: usize,
    depth: usize,
    budget: &mut usize,
) -> Result<(MmdbValue, usize)> {
    if depth > MAX_DECODE_DEPTH {
        return Err(MonarrError::Config(
            "MMDB data recursion depth exceeded".into(),
        ));
    }
    if *budget == 0 {
        return Err(MonarrError::Config(
            "MMDB decoded value budget exceeded".into(),
        ));
    }
    *budget -= 1;
    let ctrl = src
        .read_u8_at(pos)
        .map_err(|_| MonarrError::Config("MMDB unexpected EOF reading control byte".into()))?;
    let mut next = pos
        .checked_add(1)
        .ok_or_else(|| MonarrError::Config("MMDB offset overflow".into()))?;
    let mut ty = ctrl >> 5;
    if ty == 0 {
        let ext = src
            .read_u8_at(next)
            .map_err(|_| MonarrError::Config("MMDB unexpected EOF reading extended type".into()))?;
        next = next
            .checked_add(1)
            .ok_or_else(|| MonarrError::Config("MMDB offset overflow".into()))?;
        ty = ext
            .checked_add(7)
            .ok_or_else(|| MonarrError::Config("MMDB extended type overflow".into()))?;
    }

    // Pointer (type 1) encodes size differently and skips normal payload size logic.
    if ty == 1 {
        let ptr_size = (ctrl >> 3) & 0x03;
        let val_bits = (ctrl & 0x07) as usize;
        let ptr_rel = match ptr_size {
            0 => {
                let b0 = src
                    .read_u8_at(next)
                    .map_err(|_| MonarrError::Config("MMDB truncated pointer".into()))?
                    as usize;
                next = next
                    .checked_add(1)
                    .ok_or_else(|| MonarrError::Config("MMDB offset overflow".into()))?;
                (val_bits << 8) | b0
            }
            1 => {
                let mut b = [0u8; 2];
                src.read_exact_at(next, &mut b)?;
                next = next
                    .checked_add(2)
                    .ok_or_else(|| MonarrError::Config("MMDB offset overflow".into()))?;
                ((val_bits << 16) | ((b[0] as usize) << 8) | (b[1] as usize))
                    .checked_add(2048)
                    .ok_or_else(|| MonarrError::Config("MMDB pointer overflow".into()))?
            }
            2 => {
                let mut b = [0u8; 3];
                src.read_exact_at(next, &mut b)?;
                next = next
                    .checked_add(3)
                    .ok_or_else(|| MonarrError::Config("MMDB offset overflow".into()))?;
                ((val_bits << 24)
                    | ((b[0] as usize) << 16)
                    | ((b[1] as usize) << 8)
                    | (b[2] as usize))
                    .checked_add(526_336)
                    .ok_or_else(|| MonarrError::Config("MMDB pointer overflow".into()))?
            }
            3 => {
                let mut b = [0u8; 4];
                src.read_exact_at(next, &mut b)?;
                next = next
                    .checked_add(4)
                    .ok_or_else(|| MonarrError::Config("MMDB offset overflow".into()))?;
                usize::try_from(u32::from_be_bytes(b))
                    .map_err(|_| MonarrError::Config("MMDB pointer overflow".into()))?
            }
            _ => unreachable!(),
        };
        let target = data_start
            .checked_add(ptr_rel)
            .ok_or_else(|| MonarrError::Config("MMDB pointer target overflow".into()))?;
        let (val, _) = decode_data_value(src, data_start, target, depth + 1, budget)?;
        return Ok((val, next));
    }

    let payload_len = {
        let raw = (ctrl & 0x1F) as usize;
        if raw < 29 {
            raw
        } else if raw == 29 {
            let b0 = src
                .read_u8_at(next)
                .map_err(|_| MonarrError::Config("MMDB truncated length".into()))?
                as usize;
            next = next
                .checked_add(1)
                .ok_or_else(|| MonarrError::Config("MMDB offset overflow".into()))?;
            29usize
                .checked_add(b0)
                .ok_or_else(|| MonarrError::Config("MMDB length overflow".into()))?
        } else if raw == 30 {
            let mut b = [0u8; 2];
            src.read_exact_at(next, &mut b)?;
            next = next
                .checked_add(2)
                .ok_or_else(|| MonarrError::Config("MMDB offset overflow".into()))?;
            285usize
                .checked_add(((b[0] as usize) << 8) | (b[1] as usize))
                .ok_or_else(|| MonarrError::Config("MMDB length overflow".into()))?
        } else {
            let mut b = [0u8; 3];
            src.read_exact_at(next, &mut b)?;
            next = next
                .checked_add(3)
                .ok_or_else(|| MonarrError::Config("MMDB offset overflow".into()))?;
            65_821usize
                .checked_add(((b[0] as usize) << 16) | ((b[1] as usize) << 8) | (b[2] as usize))
                .ok_or_else(|| MonarrError::Config("MMDB length overflow".into()))?
        }
    };

    let payload_end = next
        .checked_add(payload_len)
        .ok_or_else(|| MonarrError::Config("MMDB payload offset overflow".into()))?;

    match ty {
        2 => {
            let s = src.read_vec_at(next, payload_len)?;
            let text = String::from_utf8_lossy(&s).into_owned();
            Ok((MmdbValue::Utf8String(text), payload_end))
        }
        3 => {
            if payload_len != 8 {
                return Err(MonarrError::Config("MMDB invalid double length".into()));
            }
            let mut b = [0u8; 8];
            src.read_exact_at(next, &mut b)?;
            let v = f64::from_be_bytes(b);
            Ok((MmdbValue::Double(v), payload_end))
        }
        4 => {
            let b = src.read_vec_at(next, payload_len)?;
            Ok((MmdbValue::Bytes(b), payload_end))
        }
        5 | 6 | 9 => {
            if payload_len > 8 {
                return Err(MonarrError::Config("MMDB invalid uint length".into()));
            }
            let mut b = [0u8; 8];
            src.read_exact_at(next, &mut b[..payload_len])?;
            let mut acc = 0u64;
            for &byte in &b[..payload_len] {
                acc = (acc << 8) | byte as u64;
            }
            Ok((MmdbValue::Uint(acc), payload_end))
        }
        7 => {
            if payload_len.saturating_mul(2) > *budget {
                return Err(MonarrError::Config(
                    "MMDB map entry count exceeds decoded value budget".into(),
                ));
            }
            let mut entries = Vec::with_capacity(payload_len.min(64));
            let mut cursor = next;
            for _ in 0..payload_len {
                let (k_val, after_k) =
                    decode_data_value(src, data_start, cursor, depth + 1, budget)?;
                let key = k_val
                    .as_str()
                    .ok_or_else(|| MonarrError::Config("MMDB map key must be UTF-8".into()))?
                    .to_string();
                let (v_val, after_v) =
                    decode_data_value(src, data_start, after_k, depth + 1, budget)?;
                entries.push((key, v_val));
                cursor = after_v;
            }
            Ok((MmdbValue::Map(entries), cursor))
        }
        8 => {
            if payload_len > 4 {
                return Err(MonarrError::Config("MMDB invalid int32 length".into()));
            }
            let mut b = [0u8; 4];
            src.read_exact_at(next, &mut b[..payload_len])?;
            let mut arr = [0u8; 4];
            let pad = 4 - payload_len;
            if payload_len > 0 && (b[0] & 0x80) != 0 {
                arr.fill(0xFF);
            }
            arr[pad..].copy_from_slice(&b[..payload_len]);
            Ok((MmdbValue::Int32(i32::from_be_bytes(arr)), payload_end))
        }
        10 => {
            if payload_len > 16 {
                return Err(MonarrError::Config("MMDB invalid uint128 length".into()));
            }
            let mut b = [0u8; 16];
            src.read_exact_at(next, &mut b[..payload_len])?;
            let mut acc = 0u128;
            for &byte in &b[..payload_len] {
                acc = (acc << 8) | byte as u128;
            }
            Ok((MmdbValue::Uint128(acc), payload_end))
        }
        11 => {
            if payload_len > *budget {
                return Err(MonarrError::Config(
                    "MMDB array length exceeds decoded value budget".into(),
                ));
            }
            let mut items = Vec::with_capacity(payload_len.min(64));
            let mut cursor = next;
            for _ in 0..payload_len {
                let (item, after) = decode_data_value(src, data_start, cursor, depth + 1, budget)?;
                items.push(item);
                cursor = after;
            }
            Ok((MmdbValue::Array(items), cursor))
        }
        14 => Ok((MmdbValue::Bool(payload_len != 0), next)),
        15 => {
            if payload_len != 4 {
                return Err(MonarrError::Config("MMDB invalid float length".into()));
            }
            let mut b = [0u8; 4];
            src.read_exact_at(next, &mut b)?;
            let v = f32::from_be_bytes(b);
            Ok((MmdbValue::Float(v), payload_end))
        }
        _ => Ok((
            MmdbValue::Bytes(src.read_vec_at(next, payload_len)?),
            payload_end,
        )),
    }
}

pub use crate::net::is_non_public_ip;

#[derive(Debug, Default)]
struct GeoDatabases {
    city: Option<Arc<MmdbReader>>,
    city_path: Option<String>,
    asn: Option<Arc<MmdbReader>>,
    asn_path: Option<String>,
}

#[derive(Debug, Default)]
struct GeoLru {
    entries: HashMap<IpAddr, GeoLocation>,
    order: VecDeque<IpAddr>,
}

impl GeoLru {
    fn get(&self, ip: &IpAddr) -> Option<GeoLocation> {
        self.entries.get(ip).cloned()
    }

    fn insert(&mut self, ip: IpAddr, val: GeoLocation) {
        if let std::collections::hash_map::Entry::Occupied(mut e) = self.entries.entry(ip) {
            e.insert(val);
            return;
        }
        while self.entries.len() >= MAX_CACHE_ENTRIES {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            } else {
                break;
            }
        }
        self.order.push_back(ip);
        self.entries.insert(ip, val);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeoResolverInfo {
    pub city_loaded: bool,
    pub city_path: Option<String>,
    pub city_db_type: Option<String>,
    pub city_build_epoch: Option<u64>,
    pub asn_loaded: bool,
    pub asn_path: Option<String>,
    pub cache_entries: usize,
}

#[derive(Debug, Default)]
pub struct GeoResolver {
    dbs: RwLock<GeoDatabases>,
    cache: Mutex<GeoLru>,
}

impl GeoResolver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reload_city_from_path(&self, path: &Path) -> Result<()> {
        let reader = Arc::new(MmdbReader::from_file(path)?);
        let path_str = path.display().to_string();
        if let Ok(mut dbs) = self.dbs.write() {
            dbs.city = Some(reader);
            dbs.city_path = Some(path_str);
        }
        if let Ok(mut cache) = self.cache.lock() {
            cache.clear();
        }
        Ok(())
    }

    pub fn reload_city_from_reader(&self, reader: MmdbReader, path_label: Option<String>) {
        if let Ok(mut dbs) = self.dbs.write() {
            dbs.city = Some(Arc::new(reader));
            dbs.city_path = path_label;
        }
        if let Ok(mut cache) = self.cache.lock() {
            cache.clear();
        }
    }

    pub fn reload_asn_from_path(&self, path: &Path) -> Result<()> {
        let reader = Arc::new(MmdbReader::from_file(path)?);
        let path_str = path.display().to_string();
        if let Ok(mut dbs) = self.dbs.write() {
            dbs.asn = Some(reader);
            dbs.asn_path = Some(path_str);
        }
        if let Ok(mut cache) = self.cache.lock() {
            cache.clear();
        }
        Ok(())
    }

    pub fn reload_asn_from_reader(&self, reader: MmdbReader, path_label: Option<String>) {
        if let Ok(mut dbs) = self.dbs.write() {
            dbs.asn = Some(Arc::new(reader));
            dbs.asn_path = path_label;
        }
        if let Ok(mut cache) = self.cache.lock() {
            cache.clear();
        }
    }

    pub fn info(&self) -> GeoResolverInfo {
        let cache_entries = self.cache.lock().map(|c| c.len()).unwrap_or(0);
        let dbs = self.dbs.read().ok();
        match dbs {
            Some(g) => GeoResolverInfo {
                city_loaded: g.city.is_some(),
                city_path: g.city_path.clone(),
                city_db_type: g.city.as_ref().map(|r| r.metadata().database_type.clone()),
                city_build_epoch: g.city.as_ref().map(|r| r.metadata().build_epoch),
                asn_loaded: g.asn.is_some(),
                asn_path: g.asn_path.clone(),
                cache_entries,
            },
            None => GeoResolverInfo {
                city_loaded: false,
                city_path: None,
                city_db_type: None,
                city_build_epoch: None,
                asn_loaded: false,
                asn_path: None,
                cache_entries,
            },
        }
    }

    pub fn resolve(&self, ip: IpAddr, hint_country: Option<&str>) -> GeoLocation {
        if is_non_public_ip(ip) {
            return GeoLocation::private_node();
        }

        if let Ok(cache) = self.cache.lock() {
            if let Some(hit) = cache.get(&ip) {
                if hint_country.is_none() || hit.precision == GeoPrecision::City {
                    return hit;
                }
            }
        }

        let (city_db, asn_db) = match self.dbs.read() {
            Ok(g) => (g.city.clone(), g.asn.clone()),
            Err(_) => (None, None),
        };

        let (asn, asn_org) = asn_db
            .as_ref()
            .and_then(|db| db.lookup_raw(ip).ok().flatten())
            .map(|val| {
                let num = val
                    .get("autonomous_system_number")
                    .and_then(MmdbValue::as_u64)
                    .and_then(|n| u32::try_from(n).ok());
                let org = val
                    .get("autonomous_system_organization")
                    .and_then(MmdbValue::as_str)
                    .map(str::to_string);
                (num, org)
            })
            .unwrap_or((None, None));

        let mut loc = city_db
            .as_ref()
            .and_then(|db| db.lookup_raw(ip).ok().flatten())
            .and_then(|val| extract_city_location(&val))
            .unwrap_or_else(GeoLocation::unknown_node);

        if loc.precision == GeoPrecision::Unknown {
            if let Some(code) = loc.country_code.as_deref().or(hint_country) {
                if let Some((iso2, cname, clat, clon)) = country_centroid_any(code) {
                    loc = GeoLocation {
                        lat: clat,
                        lon: clon,
                        country_code: Some(iso2.to_string()),
                        country_name: Some(cname.to_string()),
                        city: None,
                        subdivision: None,
                        area_label: format!("{cname} ({iso2})"),
                        geo_key: format!("CC:{iso2}"),
                        asn: None,
                        asn_org: None,
                        precision: GeoPrecision::CountryCentroid,
                    };
                }
            }
        }

        loc.asn = asn;
        loc.asn_org = asn_org;

        // Only cache deterministic IP-derived results (not ephemeral hint-country overrides
        // when City DB isn't loaded, though even hint_country is per-IP in practice).
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(ip, loc.clone());
        }
        loc
    }
}

fn extract_name_en(val: &MmdbValue) -> Option<String> {
    let names = val.get("names")?;
    names
        .get("en")
        .and_then(MmdbValue::as_str)
        .or_else(|| {
            names
                .as_map()
                .and_then(|m| m.first().and_then(|(_, v)| v.as_str()))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_city_location(root: &MmdbValue) -> Option<GeoLocation> {
    let country = root
        .get("country")
        .or_else(|| root.get("registered_country"));
    let country_code = country
        .and_then(|c| c.get("iso_code"))
        .and_then(MmdbValue::as_str)
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty());
    let country_name = country.and_then(extract_name_en);

    let city = root.get("city").and_then(extract_name_en);
    let subdivisions = root.get("subdivisions").and_then(MmdbValue::as_array);
    let subdivision = subdivisions.and_then(|arr| {
        arr.last().and_then(extract_name_en).or_else(|| {
            arr.first()
                .and_then(|s| s.get("iso_code"))
                .and_then(MmdbValue::as_str)
                .map(str::to_string)
        })
    });
    let sub_code = subdivisions
        .and_then(|arr| arr.first())
        .and_then(|s| s.get("iso_code"))
        .and_then(MmdbValue::as_str)
        .map(|s| s.trim().to_ascii_uppercase());

    let loc_map = root.get("location");
    let raw_lat = loc_map
        .and_then(|l| l.get("latitude"))
        .and_then(MmdbValue::as_f64);
    let raw_lon = loc_map
        .and_then(|l| l.get("longitude"))
        .and_then(MmdbValue::as_f64);

    let valid_coords = match (raw_lat, raw_lon) {
        (Some(lat), Some(lon))
            if lat.is_finite()
                && lon.is_finite()
                && (-90.0..=90.0).contains(&lat)
                && (-180.0..=180.0).contains(&lon)
                && !(lat.abs() < 1e-4 && lon.abs() < 1e-4) =>
        {
            Some((lat as f32, lon as f32))
        }
        _ => None,
    };

    if let Some((lat, lon)) = valid_coords {
        // Quantize to ~1.1 km (0.01 deg) for privacy & clustering consistency.
        let q_lat = (lat * 100.0).round() / 100.0;
        let q_lon = (lon * 100.0).round() / 100.0;
        let cc = country_code.clone().unwrap_or_else(|| "XX".to_string());
        let area_label = match (&city, &sub_code, &subdivision, &country_code, &country_name) {
            (Some(c), Some(sc), _, Some(cc_str), _)
                if cc_str == "US" || cc_str == "CA" || cc_str == "AU" =>
            {
                format!("{c}, {sc}, {cc_str}")
            }
            (Some(c), _, Some(sub), Some(cc_str), _) if sub != c => {
                format!("{c}, {sub}, {cc_str}")
            }
            (Some(c), _, _, Some(cc_str), _) => format!("{c}, {cc_str}"),
            (Some(c), _, _, None, Some(cn)) => format!("{c}, {cn}"),
            (Some(c), _, _, None, None) => c.clone(),
            (None, _, Some(sub), Some(cc_str), _) => format!("{sub}, {cc_str}"),
            (None, _, None, Some(cc_str), Some(cn)) => format!("{cn} ({cc_str})"),
            (None, _, None, Some(cc_str), None) => cc_str.clone(),
            _ => "Mapped Region".to_string(),
        };
        let geo_key = match (&city, &sub_code, &subdivision) {
            (Some(c), Some(sc), _) => format!("{cc}:{sc}:{c}"),
            (Some(c), None, _) => format!("{cc}:{c}"),
            (None, _, Some(sub)) => format!("{cc}:SUB:{sub}"),
            (None, Some(sc), None) => format!("{cc}:SUB:{sc}"),
            (None, None, None) => format!("{cc}:{q_lat:.2}:{q_lon:.2}"),
        };
        let precision = if city.is_some() || subdivision.is_some() {
            GeoPrecision::City
        } else {
            GeoPrecision::CountryCentroid
        };
        return Some(GeoLocation {
            lat: q_lat,
            lon: q_lon,
            country_code,
            country_name,
            city,
            subdivision,
            area_label,
            geo_key,
            asn: None,
            asn_org: None,
            precision,
        });
    }

    if let Some(code) = country_code.as_deref() {
        if let Some((cname, clat, clon)) = country_centroid(code) {
            return Some(GeoLocation {
                lat: clat,
                lon: clon,
                country_code: country_code.clone(),
                country_name: country_name.or_else(|| Some(cname.to_string())),
                city: None,
                subdivision: None,
                area_label: format!("{cname} ({code})"),
                geo_key: format!("CC:{code}"),
                asn: None,
                asn_org: None,
                precision: GeoPrecision::CountryCentroid,
            });
        }
    }

    None
}

/// ISO 3166-1 alpha-2 country centroids for zero-config fallback when no City MMDB is present.
pub fn country_centroid(iso2: &str) -> Option<(&'static str, f32, f32)> {
    country_centroid_any(iso2).map(|(_, name, lat, lon)| (name, lat, lon))
}

/// Resolve either an ISO 3166-1 alpha-2 code (e.g. `"US"`, `"nl"`) or a full/common country name
/// (e.g. `"United States"`, `"Netherlands"`, `"Russian Federation"`) to `(iso2, name, lat, lon)`.
pub fn country_centroid_any(hint: &str) -> Option<(&'static str, &'static str, f32, f32)> {
    let trimmed = hint.trim();
    if trimmed.is_empty() {
        return None;
    }
    let upper = trimmed.to_ascii_uppercase();
    if upper.len() == 2 {
        if let Ok(idx) = COUNTRY_CENTROIDS.binary_search_by_key(&upper.as_str(), |(k, _, _, _)| *k)
        {
            let (code, name, lat, lon) = COUNTRY_CENTROIDS[idx];
            return Some((code, name, lat, lon));
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    let alias_iso2 = match lower.as_str() {
        "united states of america" | "usa" | "u.s." | "u.s.a." => Some("US"),
        "united kingdom" | "great britain" | "uk" | "england" => Some("GB"),
        "russian federation" => Some("RU"),
        "korea, republic of" | "republic of korea" | "south korea" => Some("KR"),
        "korea, democratic people's republic of" | "north korea" => Some("KP"),
        "czechia" | "czech republic" => Some("CZ"),
        "viet nam" => Some("VN"),
        "taiwan, province of china" | "chinese taipei" => Some("TW"),
        "hong kong" | "hong kong sar" => Some("HK"),
        "macao" | "macau" => Some("MO"),
        "iran, islamic republic of" => Some("IR"),
        "syrian arab republic" => Some("SY"),
        "venezuela, bolivarian republic of" => Some("VE"),
        "bolivia, plurinational state of" => Some("BO"),
        "tanzania, united republic of" => Some("TZ"),
        "moldova, republic of" => Some("MD"),
        "macedonia" | "north macedonia" => Some("MK"),
        "turkiye" | "türkiye" => Some("TR"),
        "the netherlands" => Some("NL"),
        _ => None,
    };
    if let Some(code) = alias_iso2 {
        if let Ok(idx) = COUNTRY_CENTROIDS.binary_search_by_key(&code, |(k, _, _, _)| *k) {
            let (c, name, lat, lon) = COUNTRY_CENTROIDS[idx];
            return Some((c, name, lat, lon));
        }
    }
    COUNTRY_CENTROIDS
        .iter()
        .find(|(_, name, _, _)| name.eq_ignore_ascii_case(trimmed))
        .map(|&(code, name, lat, lon)| (code, name, lat, lon))
}

// Sorted alphabetically by ISO-2 code for O(log n) binary search.
static COUNTRY_CENTROIDS: &[(&str, &str, f32, f32)] = &[
    ("AD", "Andorra", 42.55, 1.60),
    ("AE", "United Arab Emirates", 23.42, 53.85),
    ("AF", "Afghanistan", 33.94, 67.71),
    ("AG", "Antigua and Barbuda", 17.06, -61.80),
    ("AI", "Anguilla", 18.22, -63.07),
    ("AL", "Albania", 41.15, 20.17),
    ("AM", "Armenia", 40.07, 45.04),
    ("AO", "Angola", -11.20, 17.87),
    ("AR", "Argentina", -38.42, -63.62),
    ("AS", "American Samoa", -14.27, -170.13),
    ("AT", "Austria", 47.52, 14.55),
    ("AU", "Australia", -25.27, 133.78),
    ("AW", "Aruba", 12.52, -69.97),
    ("AX", "Aland Islands", 60.18, 19.92),
    ("AZ", "Azerbaijan", 40.14, 47.58),
    ("BA", "Bosnia and Herzegovina", 43.92, 17.68),
    ("BB", "Barbados", 13.19, -59.54),
    ("BD", "Bangladesh", 23.68, 90.36),
    ("BE", "Belgium", 50.50, 4.47),
    ("BF", "Burkina Faso", 12.24, -1.56),
    ("BG", "Bulgaria", 42.73, 25.49),
    ("BH", "Bahrain", 25.93, 50.64),
    ("BI", "Burundi", -3.37, 29.92),
    ("BJ", "Benin", 9.31, 2.32),
    ("BM", "Bermuda", 32.32, -64.76),
    ("BN", "Brunei", 4.54, 114.73),
    ("BO", "Bolivia", -16.29, -63.59),
    ("BR", "Brazil", -14.24, -51.93),
    ("BS", "Bahamas", 25.03, -77.40),
    ("BT", "Bhutan", 27.51, 90.43),
    ("BW", "Botswana", -22.33, 24.68),
    ("BY", "Belarus", 53.71, 27.95),
    ("BZ", "Belize", 17.19, -88.50),
    ("CA", "Canada", 56.13, -106.35),
    ("CD", "DR Congo", -4.04, 21.76),
    ("CF", "Central African Republic", 6.61, 20.94),
    ("CG", "Republic of the Congo", -0.23, 15.83),
    ("CH", "Switzerland", 46.82, 8.23),
    ("CI", "Ivory Coast", 7.54, -5.55),
    ("CL", "Chile", -35.68, -71.54),
    ("CM", "Cameroon", 7.37, 12.35),
    ("CN", "China", 35.86, 104.20),
    ("CO", "Colombia", 4.57, -74.30),
    ("CR", "Costa Rica", 9.75, -83.75),
    ("CU", "Cuba", 21.52, -77.78),
    ("CV", "Cape Verde", 16.00, -24.01),
    ("CW", "Curacao", 12.17, -68.99),
    ("CY", "Cyprus", 35.13, 33.43),
    ("CZ", "Czechia", 49.82, 15.47),
    ("DE", "Germany", 51.17, 10.45),
    ("DJ", "Djibouti", 11.83, 42.59),
    ("DK", "Denmark", 56.26, 9.50),
    ("DM", "Dominica", 15.41, -61.37),
    ("DO", "Dominican Republic", 18.74, -70.16),
    ("DZ", "Algeria", 28.03, 1.66),
    ("EC", "Ecuador", -1.83, -78.18),
    ("EE", "Estonia", 58.60, 25.01),
    ("EG", "Egypt", 26.82, 30.80),
    ("ER", "Eritrea", 15.18, 39.78),
    ("ES", "Spain", 40.46, -3.75),
    ("ET", "Ethiopia", 9.15, 40.49),
    ("FI", "Finland", 61.92, 25.75),
    ("FJ", "Fiji", -16.58, 179.41),
    ("FO", "Faroe Islands", 61.89, -6.91),
    ("FR", "France", 46.23, 2.21),
    ("GA", "Gabon", -0.80, 11.61),
    ("GB", "United Kingdom", 55.38, -3.44),
    ("GD", "Grenada", 12.26, -61.60),
    ("GE", "Georgia", 42.32, 43.36),
    ("GF", "French Guiana", 3.93, -53.13),
    ("GG", "Guernsey", 49.47, -2.59),
    ("GH", "Ghana", 7.95, -1.02),
    ("GI", "Gibraltar", 36.14, -5.35),
    ("GL", "Greenland", 71.71, -42.60),
    ("GM", "Gambia", 13.44, -15.31),
    ("GN", "Guinea", 9.95, -9.70),
    ("GP", "Guadeloupe", 16.99, -62.07),
    ("GQ", "Equatorial Guinea", 1.65, 10.27),
    ("GR", "Greece", 39.07, 21.82),
    ("GT", "Guatemala", 15.78, -90.23),
    ("GU", "Guam", 13.44, 144.79),
    ("GW", "Guinea-Bissau", 11.80, -15.18),
    ("GY", "Guyana", 4.86, -58.93),
    ("HK", "Hong Kong", 22.32, 114.17),
    ("HN", "Honduras", 15.20, -86.24),
    ("HR", "Croatia", 45.10, 15.20),
    ("HT", "Haiti", 18.97, -72.29),
    ("HU", "Hungary", 47.16, 19.50),
    ("ID", "Indonesia", -0.79, 113.92),
    ("IE", "Ireland", 53.41, -8.24),
    ("IL", "Israel", 31.05, 34.85),
    ("IM", "Isle of Man", 54.24, -4.55),
    ("IN", "India", 20.59, 78.96),
    ("IQ", "Iraq", 33.22, 43.68),
    ("IR", "Iran", 32.43, 53.69),
    ("IS", "Iceland", 64.96, -19.02),
    ("IT", "Italy", 41.87, 12.57),
    ("JE", "Jersey", 49.21, -2.13),
    ("JM", "Jamaica", 18.11, -77.30),
    ("JO", "Jordan", 30.59, 36.24),
    ("JP", "Japan", 36.20, 138.25),
    ("KE", "Kenya", -0.02, 37.91),
    ("KG", "Kyrgyzstan", 41.20, 74.77),
    ("KH", "Cambodia", 12.57, 104.99),
    ("KM", "Comoros", -11.88, 43.87),
    ("KN", "Saint Kitts and Nevis", 17.36, -62.78),
    ("KP", "North Korea", 40.34, 127.51),
    ("KR", "South Korea", 35.91, 127.77),
    ("KW", "Kuwait", 29.31, 47.48),
    ("KY", "Cayman Islands", 19.51, -80.57),
    ("KZ", "Kazakhstan", 48.02, 66.92),
    ("LA", "Laos", 19.86, 102.50),
    ("LB", "Lebanon", 33.85, 35.86),
    ("LC", "Saint Lucia", 13.91, -60.98),
    ("LI", "Liechtenstein", 47.17, 9.56),
    ("LK", "Sri Lanka", 7.87, 80.77),
    ("LR", "Liberia", 6.43, -9.43),
    ("LS", "Lesotho", -29.61, 28.23),
    ("LT", "Lithuania", 55.17, 23.88),
    ("LU", "Luxembourg", 49.82, 6.13),
    ("LV", "Latvia", 56.88, 24.60),
    ("LY", "Libya", 26.34, 17.23),
    ("MA", "Morocco", 31.79, -7.09),
    ("MC", "Monaco", 43.75, 7.41),
    ("MD", "Moldova", 47.41, 28.37),
    ("ME", "Montenegro", 42.71, 19.37),
    ("MG", "Madagascar", -18.77, 46.87),
    ("MK", "North Macedonia", 41.61, 21.75),
    ("ML", "Mali", 17.57, -4.00),
    ("MM", "Myanmar", 21.91, 95.96),
    ("MN", "Mongolia", 46.86, 103.85),
    ("MO", "Macao", 22.20, 113.54),
    ("MQ", "Martinique", 14.64, -61.02),
    ("MR", "Mauritania", 21.01, -10.94),
    ("MT", "Malta", 35.94, 14.38),
    ("MU", "Mauritius", -20.35, 57.55),
    ("MV", "Maldives", 3.20, 73.22),
    ("MW", "Malawi", -13.25, 34.30),
    ("MX", "Mexico", 23.63, -102.55),
    ("MY", "Malaysia", 4.21, 101.98),
    ("MZ", "Mozambique", -18.67, 35.53),
    ("NA", "Namibia", -22.96, 18.49),
    ("NC", "New Caledonia", -20.90, 165.62),
    ("NE", "Niger", 17.61, 8.08),
    ("NG", "Nigeria", 9.08, 8.68),
    ("NI", "Nicaragua", 12.87, -85.21),
    ("NL", "Netherlands", 52.13, 5.29),
    ("NO", "Norway", 60.47, 8.47),
    ("NP", "Nepal", 28.39, 84.12),
    ("NZ", "New Zealand", -40.90, 174.89),
    ("OM", "Oman", 21.51, 55.92),
    ("PA", "Panama", 8.54, -80.78),
    ("PE", "Peru", -9.19, -75.02),
    ("PF", "French Polynesia", -17.68, -149.41),
    ("PG", "Papua New Guinea", -6.31, 143.96),
    ("PH", "Philippines", 12.88, 121.77),
    ("PK", "Pakistan", 30.38, 69.35),
    ("PL", "Poland", 51.92, 19.15),
    ("PR", "Puerto Rico", 18.22, -66.59),
    ("PS", "Palestine", 31.95, 35.23),
    ("PT", "Portugal", 39.40, -8.22),
    ("PY", "Paraguay", -23.44, -58.44),
    ("QA", "Qatar", 25.35, 51.18),
    ("RE", "Reunion", -21.12, 55.54),
    ("RO", "Romania", 45.94, 24.97),
    ("RS", "Serbia", 44.02, 21.01),
    ("RU", "Russia", 61.52, 105.32),
    ("RW", "Rwanda", -1.94, 29.87),
    ("SA", "Saudi Arabia", 23.89, 45.08),
    ("SB", "Solomon Islands", -9.65, 160.16),
    ("SC", "Seychelles", -4.68, 55.49),
    ("SD", "Sudan", 12.86, 30.22),
    ("SE", "Sweden", 60.13, 18.64),
    ("SG", "Singapore", 1.35, 103.82),
    ("SI", "Slovenia", 46.15, 14.99),
    ("SK", "Slovakia", 48.67, 19.70),
    ("SL", "Sierra Leone", 8.46, -11.78),
    ("SM", "San Marino", 43.94, 12.46),
    ("SN", "Senegal", 14.50, -14.45),
    ("SO", "Somalia", 5.15, 46.20),
    ("SR", "Suriname", 3.92, -56.03),
    ("SS", "South Sudan", 6.88, 31.31),
    ("SV", "El Salvador", 13.79, -88.90),
    ("SY", "Syria", 34.80, 39.00),
    ("SZ", "Eswatini", -26.52, 31.47),
    ("TD", "Chad", 15.45, 18.73),
    ("TG", "Togo", 8.62, 0.82),
    ("TH", "Thailand", 15.87, 100.99),
    ("TJ", "Tajikistan", 38.86, 71.28),
    ("TL", "Timor-Leste", -8.87, 125.73),
    ("TM", "Turkmenistan", 38.97, 59.56),
    ("TN", "Tunisia", 33.89, 9.54),
    ("TO", "Tonga", -21.18, -175.20),
    ("TR", "Turkey", 38.96, 35.24),
    ("TT", "Trinidad and Tobago", 10.69, -61.22),
    ("TW", "Taiwan", 23.70, 120.96),
    ("TZ", "Tanzania", -6.37, 34.89),
    ("UA", "Ukraine", 48.38, 31.17),
    ("UG", "Uganda", 1.37, 32.29),
    ("US", "United States", 39.83, -98.58),
    ("UY", "Uruguay", -32.52, -55.77),
    ("UZ", "Uzbekistan", 41.38, 64.59),
    ("VC", "Saint Vincent", 12.98, -61.29),
    ("VE", "Venezuela", 6.42, -66.59),
    ("VG", "British Virgin Islands", 18.42, -64.64),
    ("VI", "U.S. Virgin Islands", 18.34, -64.90),
    ("VN", "Vietnam", 14.06, 108.28),
    ("VU", "Vanuatu", -15.38, 166.96),
    ("WS", "Samoa", -13.76, -172.10),
    ("XK", "Kosovo", 42.60, 20.90),
    ("YE", "Yemen", 15.55, 48.52),
    ("ZA", "South Africa", -30.56, 22.94),
    ("ZM", "Zambia", -13.13, 27.85),
    ("ZW", "Zimbabwe", -19.02, 29.15),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn encode_len(ty: u8, len: usize, out: &mut Vec<u8>) {
        let mut ctrl_ty = ty;
        let ext = if ty > 7 {
            ctrl_ty = 0;
            Some(ty - 7)
        } else {
            None
        };
        if len < 29 {
            out.push((ctrl_ty << 5) | (len as u8));
            if let Some(e) = ext {
                out.push(e);
            }
        } else {
            out.push((ctrl_ty << 5) | 29);
            if let Some(e) = ext {
                out.push(e);
            }
            out.push((len - 29) as u8);
        }
    }

    fn enc_str(s: &str, out: &mut Vec<u8>) {
        encode_len(2, s.len(), out);
        out.extend_from_slice(s.as_bytes());
    }

    fn enc_f64(v: f64, out: &mut Vec<u8>) {
        encode_len(3, 8, out);
        out.extend_from_slice(&v.to_be_bytes());
    }

    fn enc_uint(v: u64, out: &mut Vec<u8>) {
        let bytes = v.to_be_bytes();
        let first_nz = bytes.iter().position(|&b| b != 0).unwrap_or(8);
        let slice = &bytes[first_nz..];
        encode_len(6, slice.len(), out);
        out.extend_from_slice(slice);
    }

    fn build_synthetic_mmdb(record_size: u16, ip_version: u16) -> Vec<u8> {
        // Build a minimal valid MMDB with 2 nodes:
        // node 0: bit 0 -> node 1, bit 1 -> empty (node_count = 2)
        // node 1: bit 0 -> record at data offset 0, bit 1 -> empty
        let node_count = 2u32;
        let node_bytes = (record_size as usize * 2) / 8;
        let mut tree = vec![0u8; node_count as usize * node_bytes];

        let data_record_val = node_count + DATA_SECTION_SEPARATOR_LEN as u32; // offset 0

        let write_rec = |buf: &mut [u8], node: usize, bit: usize, val: u32| {
            let base = node * node_bytes;
            match record_size {
                24 => {
                    let off = base + bit * 3;
                    buf[off] = ((val >> 16) & 0xff) as u8;
                    buf[off + 1] = ((val >> 8) & 0xff) as u8;
                    buf[off + 2] = (val & 0xff) as u8;
                }
                28 => {
                    if bit == 0 {
                        buf[base] = ((val >> 16) & 0xff) as u8;
                        buf[base + 1] = ((val >> 8) & 0xff) as u8;
                        buf[base + 2] = (val & 0xff) as u8;
                        buf[base + 3] = (buf[base + 3] & 0x0f) | (((val >> 20) & 0xf0) as u8);
                    } else {
                        buf[base + 3] = (buf[base + 3] & 0xf0) | (((val >> 24) & 0x0f) as u8);
                        buf[base + 4] = ((val >> 16) & 0xff) as u8;
                        buf[base + 5] = ((val >> 8) & 0xff) as u8;
                        buf[base + 6] = (val & 0xff) as u8;
                    }
                }
                _ => panic!("unsupported test record_size"),
            }
        };

        // Route 0.x.x.x (bit 0 = 0, bit 1 = 0) -> data record 0; everything else -> not found
        write_rec(&mut tree, 0, 0, 1);
        write_rec(&mut tree, 0, 1, node_count);
        write_rec(&mut tree, 1, 0, data_record_val);
        write_rec(&mut tree, 1, 1, node_count);

        // Build data section with a city map at offset 0 (and test pointer inside it)
        let mut data = Vec::new();
        // Offset 0: Map with 3 keys: city, country, location
        encode_len(7, 3, &mut data);
        enc_str("city", &mut data);
        encode_len(7, 1, &mut data);
        enc_str("names", &mut data);
        encode_len(7, 1, &mut data);
        enc_str("en", &mut data);
        enc_str("Amsterdam", &mut data);

        enc_str("country", &mut data);
        encode_len(7, 2, &mut data);
        enc_str("iso_code", &mut data);
        enc_str("NL", &mut data);
        enc_str("names", &mut data);
        encode_len(7, 1, &mut data);
        enc_str("en", &mut data);
        enc_str("Netherlands", &mut data);

        enc_str("location", &mut data);
        encode_len(7, 2, &mut data);
        enc_str("latitude", &mut data);
        enc_f64(52.3676, &mut data);
        enc_str("longitude", &mut data);
        enc_f64(4.9041, &mut data);

        // Metadata section
        let mut meta = Vec::new();
        encode_len(7, 5, &mut meta);
        enc_str("node_count", &mut meta);
        enc_uint(node_count as u64, &mut meta);
        enc_str("record_size", &mut meta);
        enc_uint(record_size as u64, &mut meta);
        enc_str("ip_version", &mut meta);
        enc_uint(ip_version as u64, &mut meta);
        enc_str("database_type", &mut meta);
        enc_str("DBIP-City-Lite-Test", &mut meta);
        enc_str("build_epoch", &mut meta);
        enc_uint(1_764_700_000, &mut meta);

        let mut blob = Vec::new();
        blob.extend_from_slice(&tree);
        blob.extend_from_slice(&[0u8; DATA_SECTION_SEPARATOR_LEN]);
        blob.extend_from_slice(&data);
        blob.extend_from_slice(METADATA_MARKER);
        blob.extend_from_slice(&meta);
        blob
    }

    #[test]
    fn mmdb_24bit_and_28bit_lookup_works() {
        for rs in [24u16, 28u16] {
            let bytes = build_synthetic_mmdb(rs, 4);
            let reader = MmdbReader::from_bytes(bytes).expect("synthetic mmdb should parse");
            assert_eq!(reader.metadata().record_size, rs);

            let resolver = GeoResolver::new();
            resolver.reload_city_from_reader(reader, Some("test.mmdb".into()));

            // Matches 00... prefix (e.g. 1.2.3.4 has top two bits 0,0)
            let loc = resolver.resolve(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)), None);
            assert_eq!(loc.precision, GeoPrecision::City);
            assert_eq!(loc.city.as_deref(), Some("Amsterdam"));
            assert_eq!(loc.country_code.as_deref(), Some("NL"));
            assert_eq!(loc.area_label, "Amsterdam, NL");
            assert!((loc.lat - 52.37).abs() < 0.02);
            assert!((loc.lon - 4.90).abs() < 0.02);

            // Second lookup hits cache
            let cached = resolver.resolve(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)), None);
            assert_eq!(cached.area_label, "Amsterdam, NL");

            // Non-matching prefix falls back to Unknown (never Null Island plotted)
            let miss = resolver.resolve(IpAddr::V4(Ipv4Addr::new(200, 1, 1, 1)), None);
            assert_eq!(miss.precision, GeoPrecision::Unknown);
        }
    }

    #[test]
    fn private_and_cgnat_ips_never_plot_on_globe() {
        let resolver = GeoResolver::new();
        for ip in [
            "10.0.0.5",
            "172.16.4.2",
            "192.168.1.50",
            "100.64.12.9",
            "127.0.0.1",
            "169.254.1.1",
            "fc00::1",
            "fe80::1",
            "::1",
        ] {
            let parsed: IpAddr = ip.parse().unwrap();
            let loc = resolver.resolve(parsed, Some("US"));
            assert_eq!(
                loc.precision,
                GeoPrecision::Private,
                "expected private for {ip}"
            );
        }
    }

    #[test]
    fn country_centroid_fallback_resolves_without_mmdb() {
        let resolver = GeoResolver::new();
        let loc = resolver.resolve("8.8.8.8".parse().unwrap(), Some("DE"));
        assert_eq!(loc.precision, GeoPrecision::CountryCentroid);
        assert_eq!(loc.country_code.as_deref(), Some("DE"));
        assert!(loc.lat > 40.0 && loc.lon > 5.0);

        let loc_us = resolver.resolve("1.1.1.1".parse().unwrap(), Some("United States"));
        assert_eq!(loc_us.precision, GeoPrecision::CountryCentroid);
        assert_eq!(loc_us.country_code.as_deref(), Some("US"));
        assert_eq!(loc_us.geo_key, "CC:US");
        assert_eq!(loc_us.area_label, "United States (US)");

        let loc_nl = resolver.resolve("9.9.9.9".parse().unwrap(), Some("nl"));
        assert_eq!(loc_nl.precision, GeoPrecision::CountryCentroid);
        assert_eq!(loc_nl.country_code.as_deref(), Some("NL"));
        assert_eq!(loc_nl.geo_key, "CC:NL");
    }

    #[test]
    fn null_island_coordinates_are_rejected() {
        let mut out = Vec::new();
        encode_len(7, 2, &mut out);
        enc_str("country", &mut out);
        encode_len(7, 1, &mut out);
        enc_str("iso_code", &mut out);
        enc_str("US", &mut out);
        enc_str("location", &mut out);
        encode_len(7, 2, &mut out);
        enc_str("latitude", &mut out);
        enc_f64(0.0, &mut out);
        enc_str("longitude", &mut out);
        enc_f64(0.0, &mut out);

        let mut budget = MAX_MMDB_DECODE_NODES;
        let (val, _) = decode_data_value(&MmdbBacking::Memory(out), 0, 0, 0, &mut budget).unwrap();
        let loc = extract_city_location(&val).unwrap();
        // Should fall back to US centroid instead of (0.0, 0.0)
        assert_eq!(loc.precision, GeoPrecision::CountryCentroid);
        assert!((loc.lat - 39.83).abs() < 0.1);
    }

    #[test]
    fn mmdb_from_file_resolves_without_heap_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synthetic.mmdb");
        let bytes = build_synthetic_mmdb(24, 4);
        std::fs::write(&path, &bytes).unwrap();

        let reader = MmdbReader::from_file(&path).expect("file-backed mmdb should parse");
        assert_eq!(reader.metadata().record_size, 24);

        let resolver = GeoResolver::new();
        resolver.reload_city_from_reader(reader, Some(path.display().to_string()));

        let loc = resolver.resolve(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)), None);
        assert_eq!(loc.precision, GeoPrecision::City);
        assert_eq!(loc.city.as_deref(), Some("Amsterdam"));
        assert_eq!(loc.country_code.as_deref(), Some("NL"));
        assert_eq!(loc.area_label, "Amsterdam, NL");

        let miss = resolver.resolve(IpAddr::V4(Ipv4Addr::new(200, 1, 1, 1)), None);
        assert_eq!(miss.precision, GeoPrecision::Unknown);
    }

    #[test]
    fn cds20_mmdb_rejects_separator_pointer_ext_overflow_oversized_int32_and_pointer_dag() {
        // 1. Extended type overflow: ctrl=0x00 (ty=0), ext=0xFF -> 255 + 7 overflows u8.
        let mut budget = MAX_MMDB_DECODE_NODES;
        assert!(
            decode_data_value(&MmdbBacking::Memory(vec![0x00, 0xFF]), 0, 0, 0, &mut budget)
                .is_err()
        );

        // 2. Oversized Int32 (ty=8 => ext=1, payload_len=5).
        let mut budget = MAX_MMDB_DECODE_NODES;
        assert!(decode_data_value(
            &MmdbBacking::Memory(vec![0x05, 0x01, 0, 0, 0, 0, 1]),
            0,
            0,
            0,
            &mut budget
        )
        .is_err());

        // 3. 32-level binary pointer-DAG: each level is a 2-element array pointing to the next level.
        let mut dag = Vec::new();
        let mut offsets = Vec::new();
        for _ in 0..31 {
            offsets.push(dag.len());
            dag.push(0x02); // len = 2
            dag.push(0x04); // ext = 4 => ty = 11 (array)
            dag.push(0x20); // pointer size=0 -> placeholder
            dag.push(0x00);
            dag.push(0x20);
            dag.push(0x00);
        }
        let leaf_off = dag.len();
        dag.push(0x41); // UTF-8 string len 1
        dag.push(b'x');
        for i in 0..31 {
            let next_off = if i == 30 { leaf_off } else { offsets[i + 1] };
            let off = offsets[i];
            dag[off + 2] = 0x20 | ((next_off >> 8) as u8 & 0x07);
            dag[off + 3] = (next_off & 0xff) as u8;
            dag[off + 4] = 0x20 | ((next_off >> 8) as u8 & 0x07);
            dag[off + 5] = (next_off & 0xff) as u8;
        }
        let start = std::time::Instant::now();
        let mut budget = MAX_MMDB_DECODE_NODES;
        assert!(decode_data_value(&MmdbBacking::Memory(dag), 0, 0, 0, &mut budget).is_err());
        assert!(start.elapsed() < std::time::Duration::from_millis(200));

        // 4. Record pointing inside the 16-byte separator (node = node_count + 1).
        let mut bytes = build_synthetic_mmdb(24, 4);
        // node_count == 2: overwrite node 1 left pointer (bit 0, bytes 6..9) to node_count + 1 = 3.
        bytes[6] = 0;
        bytes[7] = 0;
        bytes[8] = 3;
        let reader = MmdbReader::from_bytes(bytes).unwrap();
        assert!(reader
            .lookup_raw(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)))
            .is_err());
    }
}
