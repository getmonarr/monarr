use anyhow::{anyhow, bail, Result};
use monarr_core::Zeroizing;
use std::io::{IsTerminal as _, Read as _};

const MAX_STDIN_BYTES: usize = 16 * 1024;

/// Execute an optional, read-only transfer qualification from a single bounded stdin JSON target.
pub(crate) async fn run() -> Result<serde_json::Value> {
    if std::io::stdin().is_terminal() {
        bail!("transfer-check refused: stdin must not be a terminal");
    }
    let stdin = std::io::stdin();
    let bytes = read_bounded_stdin_from(stdin.lock())?;
    inspect_bytes(&bytes).await
}

fn read_bounded_stdin_from<R: std::io::Read>(mut reader: R) -> Result<Zeroizing<Vec<u8>>> {
    let mut buf = Zeroizing::new(Vec::with_capacity(MAX_STDIN_BYTES + 1));
    reader
        .by_ref()
        .take((MAX_STDIN_BYTES as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|_| anyhow!("transfer-check refused: failed reading stdin"))?;
    if buf.is_empty() {
        bail!("transfer-check refused: stdin input is empty");
    }
    if buf.len() > MAX_STDIN_BYTES {
        bail!("transfer-check refused: stdin input exceeds 16 KiB limit");
    }
    Ok(buf)
}

async fn inspect_bytes(bytes: &[u8]) -> Result<serde_json::Value> {
    monarr_clients::transfer_check::inspect_json(bytes)
        .await
        .map_err(|_| anyhow!("transfer-check refused"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_bounded_stdin_rejects_empty_input() {
        let err = read_bounded_stdin_from(&b""[..]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "transfer-check refused: stdin input is empty"
        );
    }

    #[test]
    fn read_bounded_stdin_accepts_exact_16kib_limit() {
        let input = vec![b'{'; MAX_STDIN_BYTES];
        let out = read_bounded_stdin_from(&input[..]).expect("16 KiB input should fit");
        assert_eq!(out.len(), MAX_STDIN_BYTES);
    }

    #[test]
    fn read_bounded_stdin_rejects_over_16kib_limit() {
        let input = vec![b'a'; MAX_STDIN_BYTES + 1];
        let err = read_bounded_stdin_from(&input[..]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "transfer-check refused: stdin input exceeds 16 KiB limit"
        );
    }

    #[tokio::test]
    async fn inspect_bytes_rejects_invalid_json_with_static_safe_error() {
        let err = inspect_bytes(br#"{"secret":"super-secret-token""#)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert_eq!(msg, "transfer-check refused");
        assert!(!msg.contains("super-secret-token"));
    }
}
