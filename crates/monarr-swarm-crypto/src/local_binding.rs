//! Shared representation of a local file receipt. It cannot confer membership,
//! publication rights, evidence of independent service or ledger credit.
use crate::{decode_ed25519_pubkey_b64, validate_hex32, verify_ed25519_b64, SwarmCryptoError};
use serde_json::{json, Value};

pub fn message(
    id: &str,
    object_id: &str,
    sha256: &str,
    pieces_root: &str,
    size: u64,
    public_key: &str,
) -> Vec<u8> {
    json!([
        "mycelium.local.binding.v1",
        id,
        object_id,
        sha256,
        pieces_root,
        size,
        public_key
    ])
    .to_string()
    .into_bytes()
}

/// Check the signed identity and content fields. Live binding counts and
/// display hints are deliberately outside the signed statement.
pub fn verify(b: &Value, expected_signer: &str) -> Result<(), SwarmCryptoError> {
    let bad = || SwarmCryptoError::Malformed("invalid local file binding".into());
    let field = |key: &str| b[key].as_str().ok_or_else(bad);
    let id = field("id")?;
    let object = field("object_id")?;
    let size = b["size"].as_u64().ok_or_else(bad)?;
    let valid_id = |s: &str| {
        s.len() == 32
            && s.bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    };
    if !valid_id(id)
        || !valid_id(object)
        || size == 0
        || field("public_key")? != expected_signer
        || b["verified"] != true
        || b["local_only"] != true
    {
        return Err(bad());
    }
    let sha = field("sha256")?;
    let root = field("pieces_root")?;
    validate_hex32(sha, "sha256")?;
    validate_hex32(root, "pieces_root")?;
    let key = decode_ed25519_pubkey_b64(expected_signer)?;
    verify_ed25519_b64(
        &key,
        &message(id, object, sha, root, size, expected_signer),
        field("signature")?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SwarmSigningKey;

    #[test]
    fn local_receipt_binds_profile_and_content() {
        let signer = SwarmSigningKey::generate().unwrap();
        let key = signer.public_key_b64();
        let id = "a".repeat(32);
        let object = "b".repeat(32);
        let digest = "c".repeat(64);
        let root = "d".repeat(64);
        let sig = signer.sign_b64(&message(&id, &object, &digest, &root, 123, &key));
        let binding = json!({"id":id,"object_id":object,"sha256":digest,"pieces_root":root,
            "size":123,"verified":true,"local_only":true,"signature":sig,"public_key":key});
        verify(&binding, &key).unwrap();
        assert!(verify(
            &binding,
            &SwarmSigningKey::generate().unwrap().public_key_b64()
        )
        .is_err());
        for (field, value) in [
            ("id", json!(object)),
            ("object_id", json!(id)),
            ("size", json!(124)),
            ("sha256", json!(root)),
            ("pieces_root", json!(digest)),
            ("local_only", json!(false)),
            ("verified", json!(false)),
        ] {
            let mut changed = binding.clone();
            changed[field] = value;
            assert!(verify(&changed, &key).is_err());
        }
    }
}
