//! A read-only local inspector. Mycelium owns all transfers and signing state.
use crate::{
    service::{query, Request},
    Result,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use monarr_bt::merkle::verify_merkle_proof_for_file;
use monarr_storage::payload::BLOCK;
use monarr_swarm_crypto::{local_binding, validate_hex32};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

const BAD: &str = "mycelium_invalid_receipt";

fn receipt(b: &Value, signer: &str) -> Result<Value> {
    local_binding::verify(b, signer).map_err(|_| BAD)?;
    Ok(
        json!({"id":b["id"],"object_id":b["object_id"],"size":b["size"],"sha256":b["sha256"],"local_only":true,"verified":true}),
    )
}

pub async fn inspect(socket: &Path, request: Request) -> Result<Value> {
    let s = query(socket, &json!({"action":"status"})).await?;
    if s["ok"] != true || s["service"] != "myceliumd" || s["version"] != 1 {
        return Err("incompatible_mycelium");
    }
    let signer = s["profile_id"].as_str().ok_or(BAD)?;
    match request {
        Request::Mycelium => Ok(
            json!({"ok":true,"service":"myceliumd","ready":s["ready"],"storage_ready":s["storage_ready"],"catalog_ready":s["catalog_ready"],"transport_ready":s["transport_ready"]}),
        ),
        Request::Bindings { after } => {
            let reply = query(socket, &json!({"action":"bindings","after":after})).await?;
            if reply["ok"] != true {
                return Err("mycelium_bindings_unavailable");
            }
            let rows = reply["bindings"]
                .as_array()
                .ok_or(BAD)?
                .iter()
                .map(|b| receipt(b, signer))
                .collect::<Result<Vec<_>>>()?;
            Ok(json!({"ok":true,"bindings":rows,"next":reply["next"]}))
        }
        Request::MyceliumPiece { id, offset, length } => {
            if length == 0 || length > monarr_storage::payload::MAX_READ {
                return Err("invalid_range");
            }
            let reply = query(socket, &json!({"action":"inspect","id":id})).await?;
            if reply["ok"] != true || reply["binding"]["id"] != id {
                return Err("binding_unavailable");
            }
            let verified = receipt(&reply["binding"], signer)?;
            let size = verified["size"].as_u64().ok_or(BAD)?;
            let end = offset
                .checked_add(length as u64)
                .filter(|n| *n <= size)
                .ok_or("invalid_range")?;
            let root = validate_hex32(
                reply["binding"]["pieces_root"].as_str().ok_or(BAD)?,
                "pieces_root",
            )
            .map_err(|_| BAD)?;
            // Even unaligned partial reads must match the signed root. Ask for
            // complete blocks, verify each proof, and digest only the requested range.
            let mut digest = Sha256::new();
            let mut cursor = offset - offset % BLOCK as u64;
            while cursor < end {
                let mut payload =
                    query(socket, &json!({"action":"block","id":id,"offset":cursor})).await?;
                if payload["ok"] != true || payload["id"] != id || payload["offset"] != cursor {
                    return Err("read_failed");
                }
                let data = STANDARD
                    .decode(payload["data_base64"].as_str().ok_or(BAD)?)
                    .map_err(|_| BAD)?;
                let proof: Vec<[u8; 32]> =
                    serde_json::from_value(payload["proof"].take()).map_err(|_| BAD)?;
                let expected = (size - cursor).min(BLOCK as u64);
                let index = u32::try_from(cursor / BLOCK as u64).map_err(|_| "invalid_range")?;
                if data.len() as u64 != expected
                    || proof.len() > 32
                    || !verify_merkle_proof_for_file(
                        &root,
                        size,
                        0,
                        index,
                        &[Sha256::digest(&data).into()],
                        &proof,
                    )
                {
                    return Err(BAD);
                }
                digest.update(
                    &data[offset.saturating_sub(cursor) as usize
                        ..(end - cursor).min(expected) as usize],
                );
                cursor += expected;
            }
            let hash = hex::encode(digest.finalize());
            let complete = offset == 0 && length as u64 == size;
            if complete && hash != verified["sha256"] {
                return Err(BAD);
            }
            Ok(
                json!({"ok":true,"id":id,"bytes":length,"offset":offset,"sha256":hash,"range_verified":true,"full_file_verified":complete,"receipt":verified}),
            )
        }
        _ => Err("unsupported_action"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_swarm_crypto::SwarmSigningKey;

    #[test]
    fn signed_projection_binds_digest_object_and_profile() {
        let signer = SwarmSigningKey::generate().unwrap();
        let key = signer.public_key_b64();
        let digest = hex::encode(Sha256::digest(b"byte"));
        let msg = json!([
            "mycelium.local.binding.v1",
            "a".repeat(32),
            "b".repeat(32),
            digest,
            digest,
            4,
            key
        ]);
        let mut projection = json!({
            "id":"a".repeat(32),"object_id":"b".repeat(32),"size":4,
            "sha256":digest,"pieces_root":digest,"public_key":key,
            "signature":signer.sign_b64(msg.to_string().as_bytes()),
            "local_only":true,"verified":true
        });
        assert_eq!(receipt(&projection, &key).unwrap()["sha256"], digest);
        assert!(receipt(
            &projection,
            &SwarmSigningKey::generate().unwrap().public_key_b64()
        )
        .is_err());
        projection["object_id"] = json!("c".repeat(32));
        assert_eq!(receipt(&projection, &key), Err(BAD));
    }
}
