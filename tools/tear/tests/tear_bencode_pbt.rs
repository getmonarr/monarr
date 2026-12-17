use std::collections::BTreeMap;

use monarr_metainfo::bencode::{decode, decode_strict, BencodeValue};
use tear_pbt::prelude::*;

fn arb_bencode(depth: usize) -> Gen<BencodeValue> {
    if depth == 0 {
        gen::one_of(vec![
            i64::arbitrary().map(BencodeValue::Int),
            gen::vec(u8::arbitrary(), 0..=16).map(BencodeValue::Bytes),
        ])
    } else {
        gen::one_of(vec![
            i64::arbitrary().map(BencodeValue::Int),
            gen::vec(u8::arbitrary(), 0..=16).map(BencodeValue::Bytes),
            gen::vec(arb_bencode(depth - 1), 0..=4).map(BencodeValue::List),
            gen::vec(
                gen::tuple((gen::vec(u8::arbitrary(), 0..=8), arb_bencode(depth - 1))),
                0..=4,
            )
            .map(|entries| {
                let mut map = BTreeMap::new();
                for (k, v) in entries {
                    map.insert(k, v);
                }
                BencodeValue::Dict(map)
            }),
        ])
    }
}

#[derive(Clone, Debug)]
struct ArbBencode(BencodeValue);

impl Arbitrary for ArbBencode {
    fn arbitrary() -> Gen<Self> {
        arb_bencode(3).map(ArbBencode)
    }
}

#[tear_pbt::test(profile = "pr", seed = 42)]
fn prop_bencode_roundtrip(val: ArbBencode) {
    let val = val.0;
    let encoded = val.encode();
    let decoded = decode(&encoded).expect("decode(encode(val)) must succeed");
    assert_eq!(decoded, val, "decode(encode(val)) must round-trip");
    let decoded_strict = decode_strict(&encoded).expect("decode_strict(encode(val)) must succeed");
    assert_eq!(
        decoded_strict, val,
        "decode_strict(encode(val)) must round-trip"
    );
}

#[tear_pbt::test(profile = "pr", seed = 43)]
fn prop_bencode_decode_never_panics(raw: Vec<u8>) {
    let _ = decode(&raw);
    let _ = decode_strict(&raw);
}
