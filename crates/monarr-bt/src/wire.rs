use monarr_core::{MonarrError, Result};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_STR: &[u8; 19] = b"BitTorrent protocol";
pub const BLOCK_SIZE: u32 = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handshake {
    pub reserved: [u8; 8],
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
}

impl Handshake {
    pub fn new(info_hash: [u8; 20], peer_id: [u8; 20], enable_extensions: bool) -> Self {
        let mut reserved = [0u8; 8];
        if enable_extensions {
            // BEP-10 extension protocol bit (note: never advertise PEX on private torrents).
            reserved[5] |= 0x10;
        }
        Self {
            reserved,
            info_hash,
            peer_id,
        }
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
        block: Vec<u8>,
    },
    Cancel {
        index: u32,
        begin: u32,
        length: u32,
    },
}

impl PeerMessage {
    pub async fn write_to<W: AsyncWrite + Unpin>(&self, writer: &mut W) -> Result<()> {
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
                let len = (1 + bits.len()) as u32;
                writer.write_all(&len.to_be_bytes()).await?;
                writer.write_all(&[5]).await?;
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
                let len = (9 + block.len()) as u32;
                writer.write_all(&len.to_be_bytes()).await?;
                writer.write_all(&[7]).await?;
                writer.write_all(&index.to_be_bytes()).await?;
                writer.write_all(&begin.to_be_bytes()).await?;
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
        }
        writer.flush().await?;
        Ok(())
    }

    pub async fn read_from<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Self> {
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
        let mut payload = vec![0u8; len];
        reader.read_exact(&mut payload).await?;
        let msg_id = payload[0];
        let body = &payload[1..];
        match msg_id {
            0 => Ok(Self::Choke),
            1 => Ok(Self::Unchoke),
            2 => Ok(Self::Interested),
            3 => Ok(Self::NotInterested),
            4 if body.len() == 4 => Ok(Self::Have(u32::from_be_bytes(
                body.try_into().unwrap_or([0; 4]),
            ))),
            5 => Ok(Self::Bitfield(body.to_vec())),
            6 if body.len() == 12 => Ok(Self::Request {
                index: u32::from_be_bytes(body[0..4].try_into().unwrap_or([0; 4])),
                begin: u32::from_be_bytes(body[4..8].try_into().unwrap_or([0; 4])),
                length: u32::from_be_bytes(body[8..12].try_into().unwrap_or([0; 4])),
            }),
            7 if body.len() >= 8 => Ok(Self::Piece {
                index: u32::from_be_bytes(body[0..4].try_into().unwrap_or([0; 4])),
                begin: u32::from_be_bytes(body[4..8].try_into().unwrap_or([0; 4])),
                block: body[8..].to_vec(),
            }),
            8 if body.len() == 12 => Ok(Self::Cancel {
                index: u32::from_be_bytes(body[0..4].try_into().unwrap_or([0; 4])),
                begin: u32::from_be_bytes(body[4..8].try_into().unwrap_or([0; 4])),
                length: u32::from_be_bytes(body[8..12].try_into().unwrap_or([0; 4])),
            }),
            other => Err(MonarrError::Parse(format!(
                "unsupported/malformed peer message id {other}"
            ))),
        }
    }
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
            PeerMessage::KeepAlive => continue,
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
