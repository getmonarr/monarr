//! Redact the local catalog at the owner. Neither host receives the manifest,
//! its publisher, file list, torrent hashes, peer estimates or local receipts.
use super::{Daemon, Readers};
use crate::journal::Journal;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use monarr_swarm::catalog::SwarmCatalogEngine;
use monarr_swarm_crypto::verify_ed25519_b64;
use mycelium_api::{Error, Freshness, Grant, Page, Release, Result};
use serde::{Deserialize, Serialize};

pub(super) fn freshness(sequence: u64, last_synced: Option<String>) -> Freshness {
    let last_synced_unix = last_synced
        .as_deref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .and_then(|d| u64::try_from(d.timestamp()).ok());
    Freshness {
        sequence,
        last_synced_unix,
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    epoch: u64,
    before: i64,
    signature: String,
}

impl Cursor {
    fn bytes(&self, readers: &Readers, grant: &Grant, query: &str) -> Vec<u8> {
        format!(
            "mycelium.reader.v1.cursor\0{}\0{}\0{}\0{}\0{}",
            readers.generation, grant.id, self.epoch, self.before, query
        )
        .into_bytes()
    }

    fn decode(
        token: &str,
        db: &Journal,
        readers: &Readers,
        grant: &Grant,
        query: &str,
    ) -> Result<(u64, i64)> {
        let bytes = URL_SAFE_NO_PAD
            .decode(token)
            .map_err(|_| Error::StaleCursor)?;
        let cursor: Self = serde_json::from_slice(&bytes).map_err(|_| Error::StaleCursor)?;
        if cursor.before <= 0
            || verify_ed25519_b64(
                &db.signer.public_key_bytes(),
                &cursor.bytes(readers, grant, query),
                &cursor.signature,
            )
            .is_err()
        {
            return Err(Error::StaleCursor);
        }
        Ok((cursor.epoch, cursor.before))
    }

    fn encode(
        mut self,
        db: &Journal,
        readers: &Readers,
        grant: &Grant,
        query: &str,
    ) -> Result<String> {
        self.signature = db.signer.sign_b64(&self.bytes(readers, grant, query));
        Ok(URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&self).map_err(|_| Error::CatalogUnavailable)?))
    }
}

pub(super) fn opaque_id(db: &Journal, purpose: &str, value: &str) -> String {
    let bytes = format!("mycelium.reader.v1.{purpose}\0{value}");
    mycelium_api::digest(&db.signer.sign(bytes.as_bytes()))[..32].to_owned()
}

impl Daemon {
    pub(super) async fn releases(
        &self,
        grant: &Grant,
        query: &str,
        limit: u8,
        after: Option<&str>,
    ) -> Result<Page> {
        let readers = self.readers.as_ref().ok_or(Error::ReaderDenied)?;
        let cursor = if let Some(token) = after {
            let db = self.journal().map_err(|_| Error::OwnerUnavailable)?;
            Some(Cursor::decode(token, &db, readers, grant, query)?)
        } else {
            None
        };
        if !self.swarm.config().enabled {
            return Err(Error::CatalogUnavailable);
        }
        let backend = self
            .swarm
            .backend_if_open()
            .await
            .ok_or(Error::CatalogUnavailable)?;
        let engine = SwarmCatalogEngine::from_db(backend.catalog_db().clone());
        let snapshot = engine
            .reader_page(query, limit, cursor)
            .await
            .map_err(|_| Error::CatalogUnavailable)?
            .ok_or(Error::StaleCursor)?;
        let db = self.journal().map_err(|_| Error::OwnerUnavailable)?;
        let next = if snapshot.more {
            let last = snapshot.releases.last().ok_or(Error::CatalogUnavailable)?;
            let before =
                i64::try_from(last.payload().log_seq).map_err(|_| Error::CatalogUnavailable)?;
            Some(
                Cursor {
                    epoch: snapshot.epoch,
                    before,
                    signature: String::new(),
                }
                .encode(&db, readers, grant, query)?,
            )
        } else {
            None
        };
        let mut releases = Vec::with_capacity(snapshot.releases.len());
        let mut positions = Vec::with_capacity(snapshot.releases.len());
        for manifest in snapshot.releases {
            let p = manifest.payload();
            let release = Release {
                id: opaque_id(&db, "id", &p.raw_info_sha256),
                revision: opaque_id(&db, "revision", manifest.publisher_sig_b64()),
                title: p.title.clone(),
                media_kind: p.media_kind.clone(),
                season: p.season,
                episode: p.episode,
                total_bytes: p.total_bytes,
            };
            if !release.valid() {
                return Err(Error::CatalogUnavailable);
            }
            positions.push(p.log_seq);
            releases.push(release);
        }
        if let Some(follows) = &readers.follows {
            if grant.follow_operator.is_some()
                && super::active(&db, &grant.id).as_ref() == Ok(grant)
            {
                follows.listed(grant, &releases, positions)?;
            }
        }
        Ok(Page {
            catalog: freshness(snapshot.sequence, snapshot.last_synced),
            releases,
            count: snapshot.count,
            next,
            read_only: true,
        })
    }
}
