//! Decode one bounded frame. A ZIP entry has its own CRC or authenticated
//! envelope. A .tar.zst stream must carry a frame checksum for its payload.
use anyhow::{ensure, Result};
use ruzstd::decoding::StreamingDecoder;
use std::io::{BufReader, Read};

const MAX_WINDOW: u64 = 64 << 20;

pub(super) enum Container {
    Tar,
    Zip,
}

pub(super) fn decode(
    input: impl Read,
    packed: u64,
    limit: u64,
    container: Container,
    consume: impl FnOnce(&mut dyn Read) -> Result<()>,
) -> Result<()> {
    let mut input = input.take(packed);
    let mut header = [0; 5];
    input.read_exact(&mut header)?;
    let flags = header[4];
    // No skippable frames, external dictionaries or reserved flags.
    ensure!(
        header[..4] == [0x28, 0xb5, 0x2f, 0xfd] && flags & 0x1b == 0,
        "unsupported Zstandard frame"
    );
    ensure!(
        flags & 4 != 0 || matches!(container, Container::Zip),
        "missing Zstandard checksum"
    );
    let stream = BufReader::new(header.as_slice().chain(input));
    let mut reader = StreamingDecoder::new_with_max_window_size(stream, MAX_WINDOW)?;
    // Single-segment frames always have a size. An omitted size and an
    // explicit zero are both returned as zero by the decoder.
    let declared = (flags & 0xe0 != 0).then(|| reader.decoder.content_size());
    ensure!(
        declared.is_none_or(|n| n <= limit),
        "excessive Zstandard output"
    );
    let produced = {
        let mut bounded = reader.by_ref().take(limit + 1);
        consume(&mut bounded)?;
        limit + 1 - bounded.limit()
    };
    let frame = &reader.decoder;
    ensure!(
        produced <= limit
            && declared.is_none_or(|n| n == produced)
            && frame.is_finished()
            && frame.can_collect() == 0
            && frame.bytes_read_from_source() == packed,
        "invalid Zstandard frame length"
    );
    if flags & 4 != 0 {
        ensure!(
            frame.get_checksum_from_data().is_some()
                && frame.get_checksum_from_data() == frame.get_calculated_checksum(),
            "Zstandard checksum mismatch"
        );
    }
    Ok(())
}
