use async_trait::async_trait;
use chrono::Utc;
use monarr_core::config::UsenetConfig;
use monarr_core::{
    AddTransferRequest, DeletePolicy, Module, ModuleId, MonarrError, Result, TransferAction,
    TransferBackend, TransferBackendKind, TransferInfo, TransferSource, TransferState,
};
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::debug;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NzbSegment {
    pub number: u32,
    pub bytes: u64,
    pub message_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NzbFile {
    pub subject: String,
    pub poster: String,
    pub groups: Vec<String>,
    pub segments: Vec<NzbSegment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NzbDocument {
    pub files: Vec<NzbFile>,
    pub total_bytes: u64,
}

pub fn parse_nzb(xml: &str) -> Result<NzbDocument> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut files = Vec::new();
    let mut cur_file: Option<NzbFile> = None;
    let mut cur_seg: Option<NzbSegment> = None;
    let mut cur_tag = String::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Start(ref e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                cur_tag = tag.clone();
                if tag == "file" {
                    let mut subject = String::new();
                    let mut poster = String::new();
                    for attr in e.attributes().flatten() {
                        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                        let v = String::from_utf8_lossy(attr.value.as_ref()).to_string();
                        if k == "subject" {
                            subject = v;
                        } else if k == "poster" {
                            poster = v;
                        }
                    }
                    cur_file = Some(NzbFile {
                        subject,
                        poster,
                        groups: Vec::new(),
                        segments: Vec::new(),
                    });
                } else if tag == "segment" {
                    let mut number = 0u32;
                    let mut bytes = 0u64;
                    for attr in e.attributes().flatten() {
                        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                        let v = String::from_utf8_lossy(attr.value.as_ref()).to_string();
                        if k == "number" {
                            number = v.parse().unwrap_or(0);
                        } else if k == "bytes" {
                            bytes = v.parse().unwrap_or(0);
                        }
                    }
                    cur_seg = Some(NzbSegment {
                        number,
                        bytes,
                        message_id: String::new(),
                    });
                }
            }
            Ok(XmlEvent::Text(ref e)) => {
                let text = String::from_utf8_lossy(e.as_ref()).trim().to_string();
                if text.is_empty() {
                    continue;
                }
                if cur_tag == "group" {
                    if let Some(ref mut f) = cur_file {
                        f.groups.push(text);
                    }
                } else if cur_tag == "segment" {
                    if let Some(ref mut s) = cur_seg {
                        s.message_id.push_str(&text);
                    }
                }
            }
            Ok(XmlEvent::End(ref e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if tag == "segment" {
                    if let (Some(ref mut f), Some(seg)) = (&mut cur_file, cur_seg.take()) {
                        f.segments.push(seg);
                    }
                } else if tag == "file" {
                    if let Some(f) = cur_file.take() {
                        files.push(f);
                    }
                }
                cur_tag.clear();
            }
            Ok(XmlEvent::Eof) => break,
            Err(e) => return Err(MonarrError::Parse(format!("NZB parse error: {e}"))),
            _ => {}
        }
        buf.clear();
    }

    let total_bytes = files
        .iter()
        .flat_map(|f| f.segments.iter())
        .map(|s| s.bytes)
        .sum();
    Ok(NzbDocument { files, total_bytes })
}

/// Pure-Rust yEnc payload decoder (`=ybegin` .. `=yend`).
pub fn decode_yenc(input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len());
    let mut in_body = false;
    let mut escape = false;

    for line in input.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.starts_with(b"=ybegin ") {
            in_body = true;
            continue;
        }
        if line.starts_with(b"=ypart ") {
            continue;
        }
        if line.starts_with(b"=yend ") {
            break;
        }
        if !in_body {
            continue;
        }
        for &b in line {
            if escape {
                out.push(b.wrapping_sub(64).wrapping_sub(42));
                escape = false;
            } else if b == b'=' {
                escape = true;
            } else {
                out.push(b.wrapping_sub(42));
            }
        }
    }
    Ok(out)
}

#[derive(Clone)]
pub struct UsenetEngine {
    cfg: UsenetConfig,
    jobs: Arc<RwLock<BTreeMap<String, TransferInfo>>>,
}

impl UsenetEngine {
    pub fn new(cfg: UsenetConfig) -> Self {
        Self {
            cfg,
            jobs: Arc::new(RwLock::new(BTreeMap::new())),
        }
    }
}

#[async_trait]
impl TransferBackend for UsenetEngine {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Usenet
    }

    fn name(&self) -> &str {
        "usenet"
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        Ok(self.jobs.read().await.values().cloned().collect())
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        Ok(self.jobs.read().await.get(info_hash).cloned())
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        let TransferSource::NzbBytes(raw) = req.source else {
            return Err(MonarrError::Transfer {
                backend: "usenet".into(),
                message: "usenet backend only accepts NZB sources".into(),
            });
        };
        let xml = std::str::from_utf8(&raw)
            .map_err(|_| MonarrError::Parse("NZB payload is not valid UTF-8".into()))?;
        let doc = parse_nzb(xml)?;
        let id = hex::encode(&Sha256::digest(&raw)[..20]);
        let name = doc
            .files
            .first()
            .map(|f| f.subject.clone())
            .unwrap_or_else(|| id.clone());
        let info = TransferInfo {
            id: id.clone(),
            info_hash: id.clone(),
            name,
            backend: TransferBackendKind::Usenet,
            state: if req.paused {
                TransferState::Paused
            } else {
                TransferState::Queued
            },
            is_private: false,
            tracker_domain: None,
            tracker_status: Some(format!(
                "{} files, {} servers configured",
                doc.files.len(),
                self.cfg.servers.len()
            )),
            category: req.category,
            tags: req.tags,
            save_path: req
                .save_path
                .unwrap_or_else(|| self.cfg.download_dir.clone()),
            total_bytes: doc.total_bytes,
            downloaded_bytes: 0,
            uploaded_bytes: 0,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 0.0,
            ratio: 0.0,
            seed_time_secs: 0,
            added_at: Utc::now(),
            completed_at: None,
            files: Vec::new(),
        };
        self.jobs.write().await.insert(id, info.clone());
        Ok(info)
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        _delete_policy: DeletePolicy,
    ) -> Result<()> {
        let mut guard = self.jobs.write().await;
        match action {
            TransferAction::Pause => {
                if let Some(j) = guard.get_mut(info_hash) {
                    j.state = TransferState::Paused;
                }
            }
            TransferAction::Resume => {
                if let Some(j) = guard.get_mut(info_hash) {
                    j.state = TransferState::Queued;
                }
            }
            TransferAction::Recheck => {}
            TransferAction::Remove => {
                guard.remove(info_hash);
            }
        }
        Ok(())
    }

    async fn health_check(&self) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl Module for UsenetEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Usenet
    }

    fn display_name(&self) -> &'static str {
        "Usenet / NZB Engine"
    }

    fn description(&self) -> &'static str {
        "NNTP/NZB parser, pure-Rust yEnc decoder, and Usenet download queue"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(servers = self.cfg.servers.len(), "usenet module active");
        cancel.cancelled().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nzb_and_decodes_yenc() {
        let nzb = r#"<?xml version="1.0" encoding="utf-8"?>
        <nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
          <file poster="user@example.com" subject="Test.Release.mkv (1/1)">
            <groups><group>alt.binaries.test</group></groups>
            <segments><segment bytes="12345" number="1">seg1@example.com</segment></segments>
          </file>
        </nzb>"#;
        let doc = parse_nzb(nzb).unwrap();
        assert_eq!(doc.files.len(), 1);
        assert_eq!(doc.total_bytes, 12345);
        assert_eq!(doc.files[0].segments[0].message_id, "seg1@example.com");

        // Encode "Hi" -> 'H'(72)+42=114('r'), 'i'(105)+42=147(0x93)
        let encoded = b"=ybegin line=128 size=2 name=test.bin\r\nr\x93\r\n=yend size=2\r\n";
        assert_eq!(decode_yenc(encoded).unwrap(), b"Hi");
    }
}
