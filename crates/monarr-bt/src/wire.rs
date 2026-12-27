use bytes::{Bytes, BytesMut};
use monarr_core::{MonarrError, Result};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_STR: &[u8; 19] = b"BitTorrent protocol";
pub const BLOCK_SIZE: u32 = monarr_metainfo::merkle::MERKLE_BLOCK_SIZE;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handshake {
    pub reserved: [u8; 8],
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
}

impl Handshake {
    pub fn new(info_hash: [u8; 20], peer_id: [u8; 20], enable_extensions: bool) -> Self {
        Self::new_with_caps(info_hash, peer_id, enable_extensions, false)
    }

    pub fn new_with_caps(
        info_hash: [u8; 20],
        peer_id: [u8; 20],
        enable_extensions: bool,
        enable_fast: bool,
    ) -> Self {
        Self::new_with_v2_caps(info_hash, peer_id, enable_extensions, enable_fast, false)
    }

    pub fn new_with_v2_caps(
        info_hash: [u8; 20],
        peer_id: [u8; 20],
        enable_extensions: bool,
        enable_fast: bool,
        enable_v2: bool,
    ) -> Self {
        let mut reserved = [0u8; 8];
        if enable_extensions {
            // BEP-10 extension protocol bit (note: never advertise on private torrents).
            reserved[5] |= 0x10;
        }
        if enable_fast {
            // BEP-6 Fast Extension bit.
            reserved[7] |= 0x04;
        }
        if enable_v2 {
            // BEP-52 BitTorrent v2 capability bit.
            reserved[7] |= 0x10;
        }
        Self {
            reserved,
            info_hash,
            peer_id,
        }
    }

    pub fn supports_extensions(&self) -> bool {
        (self.reserved[5] & 0x10) != 0
    }

    pub fn supports_fast(&self) -> bool {
        (self.reserved[7] & 0x04) != 0
    }

    pub fn supports_v2(&self) -> bool {
        (self.reserved[7] & 0x10) != 0
    }

    pub fn encode(&self) -> [u8; 68] {
        let mut buf = [0u8; 68];
        buf[0] = 19;
        buf[1..20].copy_from_slice(PROTOCOL_STR);
        buf[20..28].copy_from_slice(&self.reserved);
        buf[28..48].copy_from_slice(&self.info_hash);
        buf[48..68].copy_from_slice(&self.peer_id);
        buf
    }

    pub async fn read_from<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Self> {
        let mut buf = [0u8; 68];
        reader.read_exact(&mut buf).await?;
        if buf[0] != 19 || &buf[1..20] != PROTOCOL_STR {
            return Err(MonarrError::Parse(
                "invalid BitTorrent handshake header".into(),
            ));
        }
        let mut reserved = [0u8; 8];
        let mut info_hash = [0u8; 20];
        let mut peer_id = [0u8; 20];
        reserved.copy_from_slice(&buf[20..28]);
        info_hash.copy_from_slice(&buf[28..48]);
        peer_id.copy_from_slice(&buf[48..68]);
        Ok(Self {
            reserved,
            info_hash,
            peer_id,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerMessage {
    KeepAlive,
    Choke,
    Unchoke,
    Interested,
    NotInterested,
    Have(u32),
    Bitfield(Vec<u8>),
    Request {
        index: u32,
        begin: u32,
        length: u32,
    },
    Piece {
        index: u32,
        begin: u32,
        block: Bytes,
    },
    Cancel {
        index: u32,
        begin: u32,
        length: u32,
    },
    Port(u16),
    SuggestPiece(u32),
    HaveAll,
    HaveNone,
    RejectRequest {
        index: u32,
        begin: u32,
        length: u32,
    },
    AllowedFast(u32),
    Extended {
        ext_id: u8,
        payload: Vec<u8>,
    },
    HashRequest {
        pieces_root: [u8; 32],
        base_layer: u32,
        index: u32,
        length: u32,
        proof_layers: u32,
    },
    Hashes {
        pieces_root: [u8; 32],
        base_layer: u32,
        index: u32,
        length: u32,
        proof_layers: u32,
        hashes: Vec<[u8; 32]>,
    },
    HashReject {
        pieces_root: [u8; 32],
        base_layer: u32,
        index: u32,
        length: u32,
        proof_layers: u32,
    },
}

impl PeerMessage {
    pub async fn write_no_flush<W: AsyncWrite + Unpin>(&self, writer: &mut W) -> Result<()> {
        match self {
            Self::KeepAlive => writer.write_all(&0u32.to_be_bytes()).await?,
            Self::Choke => writer.write_all(&[0, 0, 0, 1, 0]).await?,
            Self::Unchoke => writer.write_all(&[0, 0, 0, 1, 1]).await?,
            Self::Interested => writer.write_all(&[0, 0, 0, 1, 2]).await?,
            Self::NotInterested => writer.write_all(&[0, 0, 0, 1, 3]).await?,
            Self::Have(idx) => {
                let mut buf = [0u8; 9];
                buf[0..4].copy_from_slice(&5u32.to_be_bytes());
                buf[4] = 4;
                buf[5..9].copy_from_slice(&idx.to_be_bytes());
                writer.write_all(&buf).await?;
            }
            Self::Bitfield(bits) => {
                let len = u32::try_from(1usize.checked_add(bits.len()).ok_or_else(|| {
                    MonarrError::Parse("Bitfield message length overflow".into())
                })?)
                .map_err(|_| MonarrError::Parse("Bitfield message length overflow".into()))?;
                let mut hdr = [0u8; 5];
                hdr[0..4].copy_from_slice(&len.to_be_bytes());
                hdr[4] = 5;
                writer.write_all(&hdr).await?;
                writer.write_all(bits).await?;
            }
            Self::Request {
                index,
                begin,
                length,
            } => {
                let mut buf = [0u8; 17];
                buf[0..4].copy_from_slice(&13u32.to_be_bytes());
                buf[4] = 6;
                buf[5..9].copy_from_slice(&index.to_be_bytes());
                buf[9..13].copy_from_slice(&begin.to_be_bytes());
                buf[13..17].copy_from_slice(&length.to_be_bytes());
                writer.write_all(&buf).await?;
            }
            Self::Piece {
                index,
                begin,
                block,
            } => {
                let len =
                    u32::try_from(9usize.checked_add(block.len()).ok_or_else(|| {
                        MonarrError::Parse("Piece message length overflow".into())
                    })?)
                    .map_err(|_| MonarrError::Parse("Piece message length overflow".into()))?;
                let mut hdr = [0u8; 13];
                hdr[0..4].copy_from_slice(&len.to_be_bytes());
                hdr[4] = 7;
                hdr[5..9].copy_from_slice(&index.to_be_bytes());
                hdr[9..13].copy_from_slice(&begin.to_be_bytes());
                writer.write_all(&hdr).await?;
                writer.write_all(block).await?;
            }
            Self::Cancel {
                index,
                begin,
                length,
            } => {
                let mut buf = [0u8; 17];
                buf[0..4].copy_from_slice(&13u32.to_be_bytes());
                buf[4] = 8;
                buf[5..9].copy_from_slice(&index.to_be_bytes());
                buf[9..13].copy_from_slice(&begin.to_be_bytes());
                buf[13..17].copy_from_slice(&length.to_be_bytes());
                writer.write_all(&buf).await?;
            }
            Self::Port(port) => {
                let mut buf = [0u8; 7];
                buf[0..4].copy_from_slice(&3u32.to_be_bytes());
                buf[4] = 9;
                buf[5..7].copy_from_slice(&port.to_be_bytes());
                writer.write_all(&buf).await?;
            }
            Self::SuggestPiece(idx) => {
                let mut buf = [0u8; 9];
                buf[0..4].copy_from_slice(&5u32.to_be_bytes());
                buf[4] = 13;
                buf[5..9].copy_from_slice(&idx.to_be_bytes());
                writer.write_all(&buf).await?;
            }
            Self::HaveAll => writer.write_all(&[0, 0, 0, 1, 14]).await?,
            Self::HaveNone => writer.write_all(&[0, 0, 0, 1, 15]).await?,
            Self::RejectRequest {
                index,
                begin,
                length,
            } => {
                let mut buf = [0u8; 17];
                buf[0..4].copy_from_slice(&13u32.to_be_bytes());
                buf[4] = 16;
                buf[5..9].copy_from_slice(&index.to_be_bytes());
                buf[9..13].copy_from_slice(&begin.to_be_bytes());
                buf[13..17].copy_from_slice(&length.to_be_bytes());
                writer.write_all(&buf).await?;
            }
            Self::AllowedFast(idx) => {
                let mut buf = [0u8; 9];
                buf[0..4].copy_from_slice(&5u32.to_be_bytes());
                buf[4] = 17;
                buf[5..9].copy_from_slice(&idx.to_be_bytes());
                writer.write_all(&buf).await?;
            }
            Self::Extended { ext_id, payload } => {
                let len = u32::try_from(2usize.checked_add(payload.len()).ok_or_else(|| {
                    MonarrError::Parse("Extended message length overflow".into())
                })?)
                .map_err(|_| MonarrError::Parse("Extended message length overflow".into()))?;
                let mut hdr = [0u8; 6];
                hdr[0..4].copy_from_slice(&len.to_be_bytes());
                hdr[4] = 20;
                hdr[5] = *ext_id;
                writer.write_all(&hdr).await?;
                writer.write_all(payload).await?;
            }
            Self::HashRequest {
                pieces_root,
                base_layer,
                index,
                length,
                proof_layers,
            } => {
                let mut buf = [0u8; 53];
                buf[0..4].copy_from_slice(&49u32.to_be_bytes());
                buf[4] = 21;
                buf[5..37].copy_from_slice(pieces_root);
                buf[37..41].copy_from_slice(&base_layer.to_be_bytes());
                buf[41..45].copy_from_slice(&index.to_be_bytes());
                buf[45..49].copy_from_slice(&length.to_be_bytes());
                buf[49..53].copy_from_slice(&proof_layers.to_be_bytes());
                writer.write_all(&buf).await?;
            }
            Self::Hashes {
                pieces_root,
                base_layer,
                index,
                length,
                proof_layers,
                hashes,
            } => {
                let body_len = 48usize
                    .checked_add(hashes.len().saturating_mul(32))
                    .ok_or_else(|| MonarrError::Parse("Hashes message overflow".into()))?;
                let msg_len = u32::try_from(1 + body_len)
                    .map_err(|_| MonarrError::Parse("Hashes message length overflow".into()))?;
                let mut hdr = [0u8; 53];
                hdr[0..4].copy_from_slice(&msg_len.to_be_bytes());
                hdr[4] = 22;
                hdr[5..37].copy_from_slice(pieces_root);
                hdr[37..41].copy_from_slice(&base_layer.to_be_bytes());
                hdr[41..45].copy_from_slice(&index.to_be_bytes());
                hdr[45..49].copy_from_slice(&length.to_be_bytes());
                hdr[49..53].copy_from_slice(&proof_layers.to_be_bytes());
                writer.write_all(&hdr).await?;
                for h in hashes {
                    writer.write_all(h).await?;
                }
            }
            Self::HashReject {
                pieces_root,
                base_layer,
                index,
                length,
                proof_layers,
            } => {
                let mut buf = [0u8; 53];
                buf[0..4].copy_from_slice(&49u32.to_be_bytes());
                buf[4] = 23;
                buf[5..37].copy_from_slice(pieces_root);
                buf[37..41].copy_from_slice(&base_layer.to_be_bytes());
                buf[41..45].copy_from_slice(&index.to_be_bytes());
                buf[45..49].copy_from_slice(&length.to_be_bytes());
                buf[49..53].copy_from_slice(&proof_layers.to_be_bytes());
                writer.write_all(&buf).await?;
            }
        }
        Ok(())
    }

    pub async fn write_to<W: AsyncWrite + Unpin>(&self, writer: &mut W) -> Result<()> {
        self.write_no_flush(writer).await?;
        writer.flush().await?;
        Ok(())
    }

    pub async fn read_from<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Self> {
        let mut scratch = BytesMut::with_capacity(64);
        Self::read_from_buf(reader, &mut scratch).await
    }

    pub async fn read_from_buf<R: AsyncRead + Unpin>(
        reader: &mut R,
        scratch: &mut BytesMut,
    ) -> Result<Self> {
        let mut len_buf = [0u8; 4];
        reader.read_exact(&mut len_buf).await?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 {
            return Ok(Self::KeepAlive);
        }
        if len > 4 * 1024 * 1024 {
            return Err(MonarrError::Parse(format!(
                "peer message length {len} exceeds safety bound"
            )));
        }
        // Read through the Piece header first. Control messages reuse the scratch
        // buffer, while a queued Piece owns just its payload.
        let prefix_len = len.min(9);
        scratch.resize(prefix_len, 0);
        reader.read_exact(&mut scratch[..]).await?;
        let msg_id = scratch[0];
        let parsed = if msg_id == 7 && len >= 9 {
            let index = u32::from_be_bytes(scratch[1..5].try_into().unwrap_or([0; 4]));
            let begin = u32::from_be_bytes(scratch[5..9].try_into().unwrap_or([0; 4]));
            let block_len = len - 9;
            if block_len == 0 || block_len > 2 * BLOCK_SIZE as usize {
                return Err(MonarrError::Parse(format!(
                    "invalid Piece block length {block_len}"
                )));
            }
            // Bound the reader even if the allocator provides excess capacity.
            let mut payload = reader.take(block_len as u64);
            let mut block = BytesMut::with_capacity(block_len);
            while block.len() < block_len {
                if payload.read_buf(&mut block).await? == 0 {
                    return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
                }
            }
            Ok(Self::Piece {
                index,
                begin,
                block: block.freeze(),
            })
        } else {
            if len > prefix_len {
                scratch.resize(len, 0);
                reader.read_exact(&mut scratch[prefix_len..]).await?;
            }
            let body = &scratch[1..len];
            match msg_id {
                0 if body.is_empty() => Ok(Self::Choke),
                1 if body.is_empty() => Ok(Self::Unchoke),
                2 if body.is_empty() => Ok(Self::Interested),
                3 if body.is_empty() => Ok(Self::NotInterested),
                4 if body.len() == 4 => Ok(Self::Have(u32::from_be_bytes(
                    body.try_into().unwrap_or([0; 4]),
                ))),
                5 => Ok(Self::Bitfield(body.to_vec())),
                6 if body.len() == 12 => Ok(Self::Request {
                    index: u32::from_be_bytes(body[0..4].try_into().unwrap_or([0; 4])),
                    begin: u32::from_be_bytes(body[4..8].try_into().unwrap_or([0; 4])),
                    length: u32::from_be_bytes(body[8..12].try_into().unwrap_or([0; 4])),
                }),
                8 if body.len() == 12 => Ok(Self::Cancel {
                    index: u32::from_be_bytes(body[0..4].try_into().unwrap_or([0; 4])),
                    begin: u32::from_be_bytes(body[4..8].try_into().unwrap_or([0; 4])),
                    length: u32::from_be_bytes(body[8..12].try_into().unwrap_or([0; 4])),
                }),
                9 if body.len() == 2 => Ok(Self::Port(u16::from_be_bytes(
                    body.try_into().unwrap_or([0; 2]),
                ))),
                13 if body.len() == 4 => Ok(Self::SuggestPiece(u32::from_be_bytes(
                    body.try_into().unwrap_or([0; 4]),
                ))),
                14 if body.is_empty() => Ok(Self::HaveAll),
                15 if body.is_empty() => Ok(Self::HaveNone),
                16 if body.len() == 12 => Ok(Self::RejectRequest {
                    index: u32::from_be_bytes(body[0..4].try_into().unwrap_or([0; 4])),
                    begin: u32::from_be_bytes(body[4..8].try_into().unwrap_or([0; 4])),
                    length: u32::from_be_bytes(body[8..12].try_into().unwrap_or([0; 4])),
                }),
                17 if body.len() == 4 => Ok(Self::AllowedFast(u32::from_be_bytes(
                    body.try_into().unwrap_or([0; 4]),
                ))),
                20 if !body.is_empty() => Ok(Self::Extended {
                    ext_id: body[0],
                    payload: body[1..].to_vec(),
                }),
                21 if body.len() == 48 => {
                    let mut pieces_root = [0u8; 32];
                    pieces_root.copy_from_slice(&body[..32]);
                    Ok(Self::HashRequest {
                        pieces_root,
                        base_layer: u32::from_be_bytes(body[32..36].try_into().unwrap_or([0; 4])),
                        index: u32::from_be_bytes(body[36..40].try_into().unwrap_or([0; 4])),
                        length: u32::from_be_bytes(body[40..44].try_into().unwrap_or([0; 4])),
                        proof_layers: u32::from_be_bytes(body[44..48].try_into().unwrap_or([0; 4])),
                    })
                }
                22 if body.len() >= 48 && (body.len() - 48).is_multiple_of(32) => {
                    let mut pieces_root = [0u8; 32];
                    pieces_root.copy_from_slice(&body[..32]);
                    let mut hashes = Vec::with_capacity((body.len() - 48) / 32);
                    for chunk in body[48..].as_chunks::<32>().0 {
                        let mut h = [0u8; 32];
                        h.copy_from_slice(chunk);
                        hashes.push(h);
                    }
                    Ok(Self::Hashes {
                        pieces_root,
                        base_layer: u32::from_be_bytes(body[32..36].try_into().unwrap_or([0; 4])),
                        index: u32::from_be_bytes(body[36..40].try_into().unwrap_or([0; 4])),
                        length: u32::from_be_bytes(body[40..44].try_into().unwrap_or([0; 4])),
                        proof_layers: u32::from_be_bytes(body[44..48].try_into().unwrap_or([0; 4])),
                        hashes,
                    })
                }
                23 if body.len() == 48 => {
                    let mut pieces_root = [0u8; 32];
                    pieces_root.copy_from_slice(&body[..32]);
                    Ok(Self::HashReject {
                        pieces_root,
                        base_layer: u32::from_be_bytes(body[32..36].try_into().unwrap_or([0; 4])),
                        index: u32::from_be_bytes(body[36..40].try_into().unwrap_or([0; 4])),
                        length: u32::from_be_bytes(body[40..44].try_into().unwrap_or([0; 4])),
                        proof_layers: u32::from_be_bytes(body[44..48].try_into().unwrap_or([0; 4])),
                    })
                }
                other => Err(MonarrError::Parse(format!(
                    "unsupported/malformed peer message id {other}"
                ))),
            }
        };
        if scratch.capacity() > 64 * 1024 {
            *scratch = BytesMut::with_capacity(64);
        } else {
            scratch.clear();
        }
        parsed
    }
}

pub fn decode_peer_client(peer_id: &[u8; 20]) -> String {
    if peer_id[0] == b'-' && peer_id[7] == b'-' {
        let code = &peer_id[1..3];
        let ver = std::str::from_utf8(&peer_id[3..7]).unwrap_or("????");
        let name = match code {
            b"MN" => "Monarr",
            b"qB" => "qBittorrent",
            b"TR" => "Transmission",
            b"DE" => "Deluge",
            b"lt" | b"LT" => "libtorrent",
            b"UT" => "uTorrent",
            b"AZ" => "Azureus/Vuze",
            b"RT" => "rTorrent",
            _ => std::str::from_utf8(code).unwrap_or("Unknown"),
        };
        return format!("{name} {ver}");
    }
    String::from_utf8_lossy(&peer_id[..8]).to_string()
}

pub fn verify_piece_sha1(data: &[u8], expected: &[u8; 20]) -> bool {
    let digest = Sha1::digest(data);
    digest.as_slice() == expected
}

/// Download a single piece over an already-connected BEP-3 stream and verify its SHA-1 hash.
pub async fn fetch_verified_piece<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    info_hash: [u8; 20],
    peer_id: [u8; 20],
    piece_index: u32,
    piece_len: usize,
    expected_sha1: &[u8; 20],
    is_private: bool,
) -> Result<Vec<u8>> {
    // On private torrents, disable BEP-10 extensions by default so PEX cannot be negotiated.
    let hs = Handshake::new(info_hash, peer_id, !is_private);
    stream.write_all(&hs.encode()).await?;
    stream.flush().await?;

    let remote_hs = Handshake::read_from(stream).await?;
    if remote_hs.info_hash != info_hash {
        return Err(MonarrError::Policy("peer info_hash mismatch".into()));
    }

    PeerMessage::Interested.write_to(stream).await?;

    // Wait for Unchoke (skipping optional Bitfield/Have/KeepAlive).
    loop {
        match PeerMessage::read_from(stream).await? {
            PeerMessage::Unchoke => break,
            PeerMessage::Bitfield(_) | PeerMessage::Have(_) | PeerMessage::KeepAlive => continue,
            PeerMessage::Choke => {
                return Err(MonarrError::Transfer {
                    backend: "native_bt".into(),
                    message: "peer choked connection".into(),
                })
            }
            _ => continue,
        }
    }

    let mut piece = vec![0u8; piece_len];
    let mut offset = 0usize;
    while offset < piece_len {
        let req_len = (BLOCK_SIZE as usize).min(piece_len - offset);
        PeerMessage::Request {
            index: piece_index,
            begin: offset as u32,
            length: req_len as u32,
        }
        .write_to(stream)
        .await?;

        match PeerMessage::read_from(stream).await? {
            PeerMessage::Piece {
                index,
                begin,
                block,
            } if index == piece_index && begin == offset as u32 && block.len() == req_len => {
                piece[offset..offset + req_len].copy_from_slice(&block);
                offset += req_len;
            }
            PeerMessage::KeepAlive
            | PeerMessage::Have(_)
            | PeerMessage::Port(_)
            | PeerMessage::SuggestPiece(_)
            | PeerMessage::AllowedFast(_) => continue,
            other => {
                return Err(MonarrError::Transfer {
                    backend: "native_bt".into(),
                    message: format!("unexpected message during piece fetch: {other:?}"),
                });
            }
        }
    }

    if !verify_piece_sha1(&piece, expected_sha1) {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: format!("SHA-1 mismatch on piece {piece_index}"),
        });
    }
    Ok(piece)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[tokio::test]
    async fn read_from_buf_reuses_slab_for_multiple_piece_frames() {
        let mut wire = Vec::new();
        let b1 = vec![0x11u8; BLOCK_SIZE as usize];
        let b2 = vec![0x22u8; BLOCK_SIZE as usize];
        PeerMessage::Piece {
            index: 3,
            begin: 0,
            block: Bytes::from(b1.clone()),
        }
        .write_no_flush(&mut wire)
        .await
        .unwrap();
        PeerMessage::Piece {
            index: 3,
            begin: BLOCK_SIZE,
            block: Bytes::from(b2.clone()),
        }
        .write_no_flush(&mut wire)
        .await
        .unwrap();

        let mut reader = Cursor::new(wire);
        let mut scratch = BytesMut::with_capacity(64 * 1024);
        let m1 = PeerMessage::read_from_buf(&mut reader, &mut scratch)
            .await
            .unwrap();
        let cap_after_first = scratch.capacity();
        assert!(
            cap_after_first >= 32 * 1024,
            "slab capacity must stay reusable after Piece decoding, got {cap_after_first}"
        );
        let m2 = PeerMessage::read_from_buf(&mut reader, &mut scratch)
            .await
            .unwrap();
        assert_eq!(
            m1,
            PeerMessage::Piece {
                index: 3,
                begin: 0,
                block: Bytes::from(b1),
            }
        );
        assert_eq!(
            m2,
            PeerMessage::Piece {
                index: 3,
                begin: BLOCK_SIZE,
                block: Bytes::from(b2),
            }
        );
    }

    #[tokio::test]
    async fn fragmented_piece_keeps_small_scratch_and_stops_at_frame_boundary() {
        let piece = PeerMessage::Piece {
            index: 7,
            begin: BLOCK_SIZE,
            block: Bytes::from(vec![0xA5; BLOCK_SIZE as usize]),
        };
        let mut wire = Vec::new();
        piece.write_no_flush(&mut wire).await.unwrap();
        let end = wire.len();
        PeerMessage::Choke.write_no_flush(&mut wire).await.unwrap();
        let mut reader = (&wire[..17]).chain(&wire[17..]);
        let mut scratch = BytesMut::with_capacity(64);
        let decoded = PeerMessage::read_from_buf(&mut reader, &mut scratch)
            .await
            .unwrap();
        assert!(scratch.capacity() < BLOCK_SIZE as usize);
        assert_eq!(
            PeerMessage::read_from_buf(&mut reader, &mut scratch)
                .await
                .unwrap(),
            PeerMessage::Choke
        );
        assert_eq!(decoded, piece);

        let err = PeerMessage::read_from(&mut &wire[..end - 1])
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Io(e) if e.kind() == std::io::ErrorKind::UnexpectedEof));
    }

    #[tokio::test]
    async fn invalid_piece_lengths_are_rejected_before_reading_payload() {
        for block_len in [0, 2 * BLOCK_SIZE + 1] {
            let mut header = [0u8; 13];
            header[..4].copy_from_slice(&(9 + block_len).to_be_bytes());
            header[4] = 7;
            let err = PeerMessage::read_from(&mut &header[..]).await.unwrap_err();
            assert!(matches!(err, MonarrError::Parse(_)));
        }
    }

    #[tokio::test]
    async fn bep52_hash_messages_roundtrip() {
        let msgs = [
            PeerMessage::HashRequest {
                pieces_root: [0x11; 32],
                base_layer: 1,
                index: 0,
                length: 2,
                proof_layers: 1,
            },
            PeerMessage::Hashes {
                pieces_root: [0x22; 32],
                base_layer: 1,
                index: 2,
                length: 2,
                proof_layers: 0,
                hashes: vec![[0xAA; 32], [0xBB; 32]],
            },
            PeerMessage::HashReject {
                pieces_root: [0x33; 32],
                base_layer: 1,
                index: 4,
                length: 2,
                proof_layers: 0,
            },
        ];
        let mut buf = Vec::new();
        for m in &msgs {
            m.write_to(&mut buf).await.unwrap();
        }
        let mut cur = &buf[..];
        let mut scratch = BytesMut::new();
        for expected in &msgs {
            let decoded = PeerMessage::read_from_buf(&mut cur, &mut scratch)
                .await
                .unwrap();
            assert_eq!(&decoded, expected);
        }
    }

    #[tokio::test]
    async fn read_from_buf_caps_scratch_and_shrinks_after_large_frame() {
        let mut wire = Vec::new();
        // Large 128 KiB Bitfield frame followed by a normal 16 KiB Piece frame.
        PeerMessage::Bitfield(vec![0xAAu8; 128 * 1024])
            .write_no_flush(&mut wire)
            .await
            .unwrap();
        let block = vec![0x33u8; BLOCK_SIZE as usize];
        PeerMessage::Piece {
            index: 1,
            begin: 0,
            block: Bytes::from(block.clone()),
        }
        .write_no_flush(&mut wire)
        .await
        .unwrap();

        let mut reader = Cursor::new(wire);
        let mut scratch = BytesMut::with_capacity(24 * 1024);
        let m1 = PeerMessage::read_from_buf(&mut reader, &mut scratch)
            .await
            .unwrap();
        assert!(matches!(m1, PeerMessage::Bitfield(ref b) if b.len() == 128 * 1024));
        assert!(
            scratch.capacity() <= 64 * 1024,
            "scratch should shrink back after oversized frame, got {}",
            scratch.capacity()
        );
        let m2 = PeerMessage::read_from_buf(&mut reader, &mut scratch)
            .await
            .unwrap();
        assert_eq!(
            m2,
            PeerMessage::Piece {
                index: 1,
                begin: 0,
                block: Bytes::from(block),
            }
        );
        assert!(
            scratch.capacity() <= 64 * 1024,
            "scratch must not inflate to 256 KiB on 16 KiB blocks, got {}",
            scratch.capacity()
        );
    }

    #[tokio::test]
    async fn rejects_non_empty_body_on_fixed_control_message_ids_0_to_3() {
        for msg_id in 0u8..=3u8 {
            // Length = 2 (msg_id + 1 spurious byte) must fail parse.
            let mut wire = Vec::new();
            wire.extend_from_slice(&2u32.to_be_bytes());
            wire.push(msg_id);
            wire.push(0x99);
            let mut cur = Cursor::new(wire);
            let err = PeerMessage::read_from(&mut cur).await.unwrap_err();
            assert!(
                matches!(err, MonarrError::Parse(_)),
                "expected Parse error for msg_id {msg_id} with trailing byte, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn piece_header_writes_in_single_13_byte_call_and_coalesces_in_32k_bufwriter() {
        use std::pin::Pin;
        use std::task::{Context, Poll};

        struct RecordingWriter {
            writes: Vec<usize>,
            buf: Vec<u8>,
        }
        impl AsyncWrite for RecordingWriter {
            fn poll_write(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                data: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                self.writes.push(data.len());
                self.buf.extend_from_slice(data);
                Poll::Ready(Ok(data.len()))
            }
            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        // Unbuffered: 13-byte header in 1 write + 16384-byte block in 1 write (not 4+1).
        let mut raw_rec = RecordingWriter {
            writes: Vec::new(),
            buf: Vec::new(),
        };
        let block = Bytes::from(vec![0x5Au8; BLOCK_SIZE as usize]);
        PeerMessage::Piece {
            index: 7,
            begin: 16_384,
            block: block.clone(),
        }
        .write_no_flush(&mut raw_rec)
        .await
        .unwrap();
        assert_eq!(raw_rec.writes, vec![13, BLOCK_SIZE as usize]);

        // Inside 32 KiB BufWriter: entire 16,397-byte Piece frame flushes in ONE write call.
        let inner = RecordingWriter {
            writes: Vec::new(),
            buf: Vec::new(),
        };
        let mut bw = tokio::io::BufWriter::with_capacity(32 * 1024, inner);
        PeerMessage::Piece {
            index: 7,
            begin: 16_384,
            block,
        }
        .write_to(&mut bw)
        .await
        .unwrap();
        let inner = bw.into_inner();
        assert_eq!(inner.writes, vec![13 + BLOCK_SIZE as usize]);
    }
}
