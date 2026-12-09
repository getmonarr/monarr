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
pub const MAX_BENCODE_NODES: usize = 250_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecodeMode {
    /// Lenient mode for real-world tracker/DHT/PEX bencode responses.
    /// Still enforces depth cap, node count cap, and rejects non-whitespace trailing bytes.
    Lenient,
    /// Strict canonical BEP-3 mode for `.torrent` metainfo parsing.
    /// Rejects non-canonical ints (`i-0e`, `i01e`, `i+1e`), non-canonical byte lengths
    /// (`03:abc`, `+3:abc`), duplicate or out-of-order dictionary keys, and non-whitespace
    /// trailing bytes.
    Strict,
}

fn check_trailing_bytes(input: &[u8], consumed: usize) -> Result<()> {
    if consumed != input.len() && !input[consumed..].iter().all(|b| b.is_ascii_whitespace()) {
        return Err(MonarrError::Parse(format!(
            "trailing {} bytes after bencode root",
            input.len() - consumed
        )));
    }
    Ok(())
}

fn bump_node_count(nodes: &mut usize) -> Result<()> {
    *nodes += 1;
    if *nodes > MAX_BENCODE_NODES {
        return Err(MonarrError::Parse(format!(
            "bencode node count exceeds maximum of {MAX_BENCODE_NODES}"
        )));
    }
    Ok(())
}

fn validate_canonical_int(s: &str) -> Result<()> {
    if s == "0" {
        return Ok(());
    }
    let digits = s.strip_prefix('-').unwrap_or(s);
    let bytes = digits.as_bytes();
    if bytes.is_empty()
        || !matches!(bytes[0], b'1'..=b'9')
        || !bytes.iter().all(|b| b.is_ascii_digit())
    {
        return Err(MonarrError::Parse(format!(
            "non-canonical bencode int '{s}'"
        )));
    }
    Ok(())
}

fn validate_canonical_length(len_str: &str) -> Result<()> {
    if len_str == "0" {
        return Ok(());
    }
    let bytes = len_str.as_bytes();
    if bytes.is_empty()
        || !matches!(bytes[0], b'1'..=b'9')
        || !bytes.iter().all(|b| b.is_ascii_digit())
    {
        return Err(MonarrError::Parse(format!(
            "non-canonical bencode byte string length '{len_str}'"
        )));
    }
    Ok(())
}

pub fn decode(input: &[u8]) -> Result<BencodeValue> {
    let mut nodes = 0usize;
    let (val, consumed) = decode_at(input, 0, 0, &mut nodes, DecodeMode::Lenient)?;
    check_trailing_bytes(input, consumed)?;
    Ok(val)
}

/// Strictly decodes a canonical BEP-3 bencode document (rejecting non-canonical integers,
/// non-canonical byte-string lengths, duplicate or unsorted dictionary keys, and trailing
/// non-whitespace bytes).
pub fn decode_strict(input: &[u8]) -> Result<BencodeValue> {
    let mut nodes = 0usize;
    let (val, consumed) = decode_at(input, 0, 0, &mut nodes, DecodeMode::Strict)?;
    check_trailing_bytes(input, consumed)?;
    Ok(val)
}

/// Decodes a bencode document in strict canonical BEP-3 mode and simultaneously extracts the
/// exact raw byte slice of the top-level `"info"` dictionary value (if present), preserving
/// byte-exactness for SHA-1/SHA-256 `info_hash` calculation.
pub fn decode_with_raw_info(input: &[u8]) -> Result<(BencodeValue, Option<&[u8]>)> {
    if input.first() != Some(&b'd') {
        let val = decode_strict(input)?;
        return Ok((val, None));
    }
    let mut nodes = 0usize;
    bump_node_count(&mut nodes)?;
    let mut pos = 1usize;
    let mut map = BTreeMap::new();
    let mut prev_key: Option<Vec<u8>> = None;
    let mut raw_info = None;
    while pos < input.len() && input[pos] != b'e' {
        let (key_val, next_pos) = decode_bytes(input, pos, DecodeMode::Strict)?;
        if map.contains_key(&key_val) {
            return Err(MonarrError::Parse(
                "duplicate key in root bencode dict".into(),
            ));
        }
        if let Some(ref prev) = prev_key {
            if key_val <= *prev {
                return Err(MonarrError::Parse(
                    "unsorted keys in root bencode dict (violates BEP-3)".into(),
                ));
            }
        }
        prev_key = Some(key_val.clone());
        let val_start = next_pos;
        let (val, val_end) = decode_at(input, val_start, 1, &mut nodes, DecodeMode::Strict)?;
        if key_val == b"info" {
            raw_info = Some(&input[val_start..val_end]);
        }
        map.insert(key_val, val);
        pos = val_end;
    }
    if pos >= input.len() || input[pos] != b'e' {
        return Err(MonarrError::Parse("unterminated root bencode dict".into()));
    }
    check_trailing_bytes(input, pos + 1)?;
    Ok((BencodeValue::Dict(map), raw_info))
}

fn decode_at(
    input: &[u8],
    pos: usize,
    depth: usize,
    nodes: &mut usize,
    mode: DecodeMode,
) -> Result<(BencodeValue, usize)> {
    if pos >= input.len() {
        return Err(MonarrError::Parse("unexpected EOF in bencode".into()));
    }
    bump_node_count(nodes)?;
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
            if mode == DecodeMode::Strict {
                validate_canonical_int(s)?;
            }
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
                let (item, next) = decode_at(input, cur, depth + 1, nodes, mode)?;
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
            let mut prev_key: Option<Vec<u8>> = None;
            while cur < input.len() && input[cur] != b'e' {
                let (k, next_k) = decode_bytes(input, cur, mode)?;
                if mode == DecodeMode::Strict {
                    if map.contains_key(&k) {
                        return Err(MonarrError::Parse("duplicate key in bencode dict".into()));
                    }
                    if let Some(ref prev) = prev_key {
                        if k <= *prev {
                            return Err(MonarrError::Parse(
                                "unsorted keys in bencode dict (violates BEP-3)".into(),
                            ));
                        }
                    }
                    prev_key = Some(k.clone());
                }
                let (v, next_v) = decode_at(input, next_k, depth + 1, nodes, mode)?;
                map.insert(k, v);
                cur = next_v;
            }
            if cur >= input.len() {
                return Err(MonarrError::Parse("unterminated bencode dict".into()));
            }
            Ok((BencodeValue::Dict(map), cur + 1))
        }
        b'0'..=b'9' => {
            let (bytes, next) = decode_bytes(input, pos, mode)?;
            Ok((BencodeValue::Bytes(bytes), next))
        }
        other => Err(MonarrError::Parse(format!(
            "unexpected bencode token 0x{other:02x} at offset {pos}"
        ))),
    }
}

fn decode_bytes(input: &[u8], pos: usize, mode: DecodeMode) -> Result<(Vec<u8>, usize)> {
    let colon = input[pos..]
        .iter()
        .position(|&b| b == b':')
        .ok_or_else(|| MonarrError::Parse("missing ':' in bencode byte string".into()))?
        + pos;
    let len_str = std::str::from_utf8(&input[pos..colon])
        .map_err(|_| MonarrError::Parse("non-utf8 bencode length".into()))?;
    if mode == DecodeMode::Strict {
        validate_canonical_length(len_str)?;
    }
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

    #[test]
    fn enforces_max_bencode_nodes_cap() {
        // Root list (1 node) + MAX_BENCODE_NODES integers = MAX_BENCODE_NODES + 1 nodes -> reject.
        let mut over = Vec::with_capacity(MAX_BENCODE_NODES * 3 + 2);
        over.push(b'l');
        for _ in 0..MAX_BENCODE_NODES {
            over.extend_from_slice(b"i0e");
        }
        over.push(b'e');
        let err = decode(&over).unwrap_err();
        assert!(err.to_string().contains("node count"));
        assert!(decode_strict(&over).is_err());

        // Wrapped inside a root dict via decode_with_raw_info -> reject as well.
        let mut dict_over = Vec::with_capacity(over.len() + 6);
        dict_over.extend_from_slice(b"d1:a");
        dict_over.extend_from_slice(&over);
        dict_over.push(b'e');
        let err = decode_with_raw_info(&dict_over).unwrap_err();
        assert!(err.to_string().contains("node count"));

        // Exact boundary: root list (1) + (MAX_BENCODE_NODES - 1) ints == MAX_BENCODE_NODES -> ok.
        let mut exact = Vec::with_capacity((MAX_BENCODE_NODES - 1) * 3 + 2);
        exact.push(b'l');
        for _ in 0..(MAX_BENCODE_NODES - 1) {
            exact.extend_from_slice(b"i0e");
        }
        exact.push(b'e');
        assert!(decode(&exact).is_ok());
    }

    #[test]
    fn strict_rejects_non_canonical_ints_and_byte_lengths() {
        for bad in [
            b"i-0e".as_slice(),
            b"i00e",
            b"i01e",
            b"i-01e",
            b"i+1e",
            b"i+0e",
            b"03:abc",
            b"00:",
            b"+3:abc",
            b"d01:ai1ee",
            b"d+1:ai1ee",
            b"d1:ai-0ee",
            b"d1:ai01ee",
            b"d1:ai+1ee",
            b"d1:a03:abce",
        ] {
            assert!(
                decode_strict(bad).is_err(),
                "decode_strict should reject {:?}",
                String::from_utf8_lossy(bad)
            );
            assert!(
                decode_with_raw_info(bad).is_err(),
                "decode_with_raw_info should reject {:?}",
                String::from_utf8_lossy(bad)
            );
        }

        // Canonical edge values must succeed in strict mode.
        assert_eq!(decode_strict(b"i0e").unwrap(), BencodeValue::Int(0));
        assert_eq!(decode_strict(b"i-1e").unwrap(), BencodeValue::Int(-1));
        assert_eq!(
            decode_strict(b"i-9223372036854775808e").unwrap(),
            BencodeValue::Int(i64::MIN)
        );
        assert_eq!(
            decode_strict(b"i9223372036854775807e").unwrap(),
            BencodeValue::Int(i64::MAX)
        );
        assert_eq!(decode_strict(b"0:").unwrap(), BencodeValue::Bytes(vec![]));
        assert_eq!(
            decode_strict(b"3:abc").unwrap(),
            BencodeValue::Bytes(b"abc".to_vec())
        );

        // Lenient tracker decode keeps tolerating quirky tracker responses with trailing newline.
        assert!(decode(b"d8:intervali01800e5:peers0:e\r\n").is_ok());
        assert!(decode(b"d1:ai1e1:ai2ee").is_ok());
    }

    #[test]
    fn strict_rejects_duplicate_dict_keys_and_trailing_garbage() {
        // Duplicate key in root dict.
        let dup_root = b"d4:infod1:ai1ee4:infod1:ai2eee";
        let err = decode_with_raw_info(dup_root).unwrap_err();
        assert!(err.to_string().contains("duplicate key"));

        // Duplicate key inside `info` dict (e.g. duplicate `private` flag differential).
        let dup_info = b"d4:infod7:privatei1e7:privatei0eee";
        let err = decode_with_raw_info(dup_info).unwrap_err();
        assert!(err.to_string().contains("duplicate key"));

        // Trailing non-whitespace garbage after root dict.
        let trailing_garbage = b"d4:infod1:ai1eeeGARBAGE";
        let err = decode_with_raw_info(trailing_garbage).unwrap_err();
        assert!(err.to_string().contains("trailing"));

        // Trailing ASCII whitespace is permitted.
        let trailing_ws = b"d4:infod1:ai1eee\r\n";
        assert!(decode_with_raw_info(trailing_ws).is_ok());
    }

    #[test]
    fn strict_enforces_bep3_ascending_dict_key_order() {
        // Out-of-order keys in root dict.
        let unsorted_root = b"d4:infod1:ai1ee8:announce3:abce";
        let err = decode_strict(unsorted_root).unwrap_err();
        assert!(err.to_string().contains("unsorted keys"), "got {err}");
        let err_raw = decode_with_raw_info(unsorted_root).unwrap_err();
        assert!(
            err_raw.to_string().contains("unsorted keys"),
            "got {err_raw}"
        );

        // Out-of-order keys inside nested `info` dict.
        let unsorted_nested = b"d4:infod1:bi2e1:ai1eee";
        let err_nested = decode_strict(unsorted_nested).unwrap_err();
        assert!(
            err_nested.to_string().contains("unsorted keys"),
            "got {err_nested}"
        );
        let err_nested_raw = decode_with_raw_info(unsorted_nested).unwrap_err();
        assert!(
            err_nested_raw.to_string().contains("unsorted keys"),
            "got {err_nested_raw}"
        );

        // Raw byte order comparison: "aa" (0x61, 0x61) > "Z" (0x5A), so "aa" before "Z" is unsorted.
        let unsorted_case = b"d2:aai1e1:Zi2ee";
        assert!(decode_strict(unsorted_case).is_err());
        assert!(decode_with_raw_info(unsorted_case).is_err());
        // Valid ascending order ("Z" < "aa").
        let sorted_case = b"d1:Zi2e2:aai1ee";
        assert!(decode_strict(sorted_case).is_ok());
        assert!(decode_with_raw_info(sorted_case).is_ok());

        // Lenient tracker decode still accepts unsorted tracker responses.
        assert!(decode(unsorted_nested).is_ok());
        assert!(decode(unsorted_root).is_ok());
    }
}
