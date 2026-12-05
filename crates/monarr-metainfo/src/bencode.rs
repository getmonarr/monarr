use monarr_core::{MonarrError, Result};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BencodeValue {
    Bytes(Vec<u8>),
    Int(i64),
    List(Vec<BencodeValue>),
    Dict(BTreeMap<Vec<u8>, BencodeValue>),
}

impl BencodeValue {
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        self.as_bytes().and_then(|b| std::str::from_utf8(b).ok())
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[BencodeValue]> {
        match self {
            Self::List(l) => Some(l),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&BTreeMap<Vec<u8>, BencodeValue>> {
        match self {
            Self::Dict(d) => Some(d),
            _ => None,
        }
    }

    pub fn dict_get(&self, key: &str) -> Option<&BencodeValue> {
        self.as_dict()?.get(key.as_bytes())
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(&mut out);
        out
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Self::Bytes(b) => {
                out.extend_from_slice(b.len().to_string().as_bytes());
                out.push(b':');
                out.extend_from_slice(b);
            }
            Self::Int(i) => {
                out.push(b'i');
                out.extend_from_slice(i.to_string().as_bytes());
                out.push(b'e');
            }
            Self::List(items) => {
                out.push(b'l');
                for item in items {
                    item.encode_into(out);
                }
                out.push(b'e');
            }
            Self::Dict(map) => {
                out.push(b'd');
                for (k, v) in map {
                    out.extend_from_slice(k.len().to_string().as_bytes());
                    out.push(b':');
                    out.extend_from_slice(k);
                    v.encode_into(out);
                }
                out.push(b'e');
            }
        }
    }
}

pub const MAX_BENCODE_DEPTH: usize = 32;

pub fn decode(input: &[u8]) -> Result<BencodeValue> {
    let (val, consumed) = decode_at(input, 0, 0)?;
    if consumed != input.len() {
        // Tolerate trailing whitespace/newlines some trackers append, reject arbitrary garbage.
        if !input[consumed..].iter().all(|b| b.is_ascii_whitespace()) {
            return Err(MonarrError::Parse(format!(
                "trailing {} bytes after bencode root",
                input.len() - consumed
            )));
        }
    }
    Ok(val)
}

/// Decodes a bencode document and simultaneously extracts the exact raw byte slice
/// of the top-level `"info"` dictionary value (if present), preserving byte-exactness
/// for SHA-1/SHA-256 `info_hash` calculation.
pub fn decode_with_raw_info(input: &[u8]) -> Result<(BencodeValue, Option<&[u8]>)> {
    if input.first() != Some(&b'd') {
        let val = decode(input)?;
        return Ok((val, None));
    }
    let mut pos = 1usize;
    let mut map = BTreeMap::new();
    let mut raw_info = None;
    while pos < input.len() && input[pos] != b'e' {
        let (key_val, next_pos) = decode_bytes(input, pos)?;
        let val_start = next_pos;
        let (val, val_end) = decode_at(input, val_start, 1)?;
        if key_val == b"info" {
            raw_info = Some(&input[val_start..val_end]);
        }
        map.insert(key_val, val);
        pos = val_end;
    }
    if pos >= input.len() || input[pos] != b'e' {
        return Err(MonarrError::Parse("unterminated root bencode dict".into()));
    }
    Ok((BencodeValue::Dict(map), raw_info))
}

fn decode_at(input: &[u8], pos: usize, depth: usize) -> Result<(BencodeValue, usize)> {
    if pos >= input.len() {
        return Err(MonarrError::Parse("unexpected EOF in bencode".into()));
    }
    match input[pos] {
        b'i' => {
            let end = input[pos + 1..]
                .iter()
                .position(|&b| b == b'e')
                .ok_or_else(|| MonarrError::Parse("unterminated bencode int".into()))?
                + pos
                + 1;
            let s = std::str::from_utf8(&input[pos + 1..end])
                .map_err(|_| MonarrError::Parse("non-utf8 bencode int".into()))?;
            let i = s
                .parse::<i64>()
                .map_err(|_| MonarrError::Parse(format!("invalid bencode int '{s}'")))?;
            Ok((BencodeValue::Int(i), end + 1))
        }
        b'l' => {
            if depth >= MAX_BENCODE_DEPTH {
                return Err(MonarrError::Parse(format!(
                    "bencode nesting exceeds maximum depth of {MAX_BENCODE_DEPTH}"
                )));
            }
            let mut cur = pos + 1;
            let mut items = Vec::new();
            while cur < input.len() && input[cur] != b'e' {
                let (item, next) = decode_at(input, cur, depth + 1)?;
                items.push(item);
                cur = next;
            }
            if cur >= input.len() {
                return Err(MonarrError::Parse("unterminated bencode list".into()));
            }
            Ok((BencodeValue::List(items), cur + 1))
        }
        b'd' => {
            if depth >= MAX_BENCODE_DEPTH {
                return Err(MonarrError::Parse(format!(
                    "bencode nesting exceeds maximum depth of {MAX_BENCODE_DEPTH}"
                )));
            }
            let mut cur = pos + 1;
            let mut map = BTreeMap::new();
            while cur < input.len() && input[cur] != b'e' {
                let (k, next_k) = decode_bytes(input, cur)?;
                let (v, next_v) = decode_at(input, next_k, depth + 1)?;
                map.insert(k, v);
                cur = next_v;
            }
            if cur >= input.len() {
                return Err(MonarrError::Parse("unterminated bencode dict".into()));
            }
            Ok((BencodeValue::Dict(map), cur + 1))
        }
        b'0'..=b'9' => {
            let (bytes, next) = decode_bytes(input, pos)?;
            Ok((BencodeValue::Bytes(bytes), next))
        }
        other => Err(MonarrError::Parse(format!(
            "unexpected bencode token 0x{other:02x} at offset {pos}"
        ))),
    }
}

fn decode_bytes(input: &[u8], pos: usize) -> Result<(Vec<u8>, usize)> {
    let colon = input[pos..]
        .iter()
        .position(|&b| b == b':')
        .ok_or_else(|| MonarrError::Parse("missing ':' in bencode byte string".into()))?
        + pos;
    let len_str = std::str::from_utf8(&input[pos..colon])
        .map_err(|_| MonarrError::Parse("non-utf8 bencode length".into()))?;
    let len = len_str
        .parse::<usize>()
        .map_err(|_| MonarrError::Parse(format!("invalid bencode length '{len_str}'")))?;
    let start = colon + 1;
    let end = start
        .checked_add(len)
        .ok_or_else(|| MonarrError::Parse("bencode byte string length overflow".into()))?;
    if end > input.len() {
        return Err(MonarrError::Parse(
            "bencode byte string exceeds input".into(),
        ));
    }
    Ok((input[start..end].to_vec(), end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_nested_bencode_and_extracts_raw_info() {
        let mut info = BTreeMap::new();
        info.insert(b"name".to_vec(), BencodeValue::Bytes(b"demo.mkv".to_vec()));
        info.insert(b"length".to_vec(), BencodeValue::Int(4096));
        info.insert(b"private".to_vec(), BencodeValue::Int(1));

        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"https://tracker.test/announce".to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info.clone()));

        let encoded = BencodeValue::Dict(root.clone()).encode();
        let (decoded, raw_info) = decode_with_raw_info(&encoded).unwrap();
        assert_eq!(decoded, BencodeValue::Dict(root));
        assert_eq!(
            raw_info.unwrap(),
            BencodeValue::Dict(info).encode().as_slice()
        );
    }

    #[test]
    fn enforces_max_bencode_depth_across_lists_and_dicts() {
        let ok_lists = format!(
            "{}i42e{}",
            "l".repeat(MAX_BENCODE_DEPTH),
            "e".repeat(MAX_BENCODE_DEPTH)
        );
        assert!(decode(ok_lists.as_bytes()).is_ok());

        let deep_lists = format!(
            "{}i42e{}",
            "l".repeat(MAX_BENCODE_DEPTH + 1),
            "e".repeat(MAX_BENCODE_DEPTH + 1)
        );
        let err = decode(deep_lists.as_bytes()).unwrap_err();
        assert!(err.to_string().contains("maximum depth"));

        // Mixed dicts/lists exceeding MAX_BENCODE_DEPTH via both decode and decode_with_raw_info.
        let mut deep_dicts = Vec::new();
        for _ in 0..=MAX_BENCODE_DEPTH {
            deep_dicts.extend_from_slice(b"d1:a");
        }
        deep_dicts.extend_from_slice(b"i1e");
        deep_dicts.extend(std::iter::repeat_n(b'e', MAX_BENCODE_DEPTH + 1));
        assert!(decode(&deep_dicts).is_err());
        assert!(decode_with_raw_info(&deep_dicts).is_err());
    }
}
