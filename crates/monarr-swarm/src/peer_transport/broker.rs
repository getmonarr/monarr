//! Opt-in reader for an existing storage owner. This module has no storage
//! mutation path. Only torrent metadata is staged in the embedded profile.
use super::*;
use monarr_storage::payload::{Client, Object};

fn held() -> MonarrError {
    MonarrError::Policy("managed seed unavailable or approval changed".into())
}

use super::layout::{Layout, Span};
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Binding {
    owner: String,
    object_id: String,
    device: u64,
    inode: u64,
    sha256: String,
}

// The inline form keeps the exact serialized receipt used by existing
// single-file reservations. Pack entries are ordered by catalog file index.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged, deny_unknown_fields)]
enum Holdings {
    Single(Binding),
    Pack { files: Vec<Binding> },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Approval {
    swarm_id: String,
    member_id: String,
    pool_id: String,
    #[serde(flatten)]
    holdings: Holdings,
    info_hash_v1: String,
    info_hash_v2: String,
}

/// Identity of one real file in the order used by the catalog. A local
/// receipt binds these fields. The broker separately checks device and inode.
pub struct ApprovedSeedFile {
    pub owner: String,
    pub object_id: String,
    pub sha256: String,
    pub size: u64,
    pub pieces_root: String,
}

/// Read-only projection of a single operator approval. This uses the same
/// parser and layout as the serving transport, without contacting storage.
pub struct ApprovedSeed {
    pub pool_id: String,
    pub files: Vec<ApprovedSeedFile>,
}

impl ApprovedSeed {
    pub fn from_approval(
        bytes: &[u8],
        meta: &TorrentMetainfo,
        swarm: &str,
        member: &str,
    ) -> Result<Self> {
        if bytes.len() > 1024 * 1024 {
            return Err(held());
        }
        let [approval]: [Approval; 1] = serde_json::from_slice(bytes).map_err(|_| held())?;
        let layout = Layout::new(meta)?;
        approval.validate_for(swarm, member, meta, &layout)?;
        let mut files = Vec::with_capacity(layout.spans.len());
        for span in layout.spans {
            let file = &meta.files[span.entry];
            let pin = &approval.files()[span.catalog];
            files.push(ApprovedSeedFile {
                owner: pin.owner.clone(),
                object_id: pin.object_id.clone(),
                sha256: pin.sha256.clone(),
                size: file.length,
                pieces_root: hex::encode(file.pieces_root.ok_or_else(held)?),
            });
        }
        Ok(Self {
            pool_id: approval.pool_id,
            files,
        })
    }
}

pub(super) struct Sources {
    client: Client,
    approvals: BTreeMap<String, Approval>,
}

impl Binding {
    fn check(&self, object: &Object, meta: &TorrentMetainfo, span: Span) -> Result<()> {
        let file = &meta.files[span.entry];
        if object.object_id != self.object_id
            || object.size != file.length
            || object.sha256 != self.sha256
            || object.device != self.device
            || object.inode != self.inode
            || file.pieces_root.map(hex::encode).as_deref() != Some(&object.pieces_root)
        {
            return Err(held());
        }
        Ok(())
    }

    async fn pin(&self, client: &Client, meta: &TorrentMetainfo, span: Span) -> Result<File> {
        let (obj, file) = client.pin_object(&self.owner).await.map_err(|_| held())?;
        self.check(&obj, meta, span)?;
        Ok(file)
    }
}

impl Approval {
    fn files(&self) -> &[Binding] {
        match &self.holdings {
            Holdings::Single(file) => std::slice::from_ref(file),
            Holdings::Pack { files } => files,
        }
    }

    fn validate_for(
        &self,
        swarm: &str,
        member: &str,
        meta: &TorrentMetainfo,
        layout: &Layout,
    ) -> Result<()> {
        let valid_id = |s: &str| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if !valid_id(&self.pool_id)
            || self.member_id != member
            || self.swarm_id != swarm
            || self.info_hash_v1 != meta.info_hash_v1_hex
            || meta.info_hash_v2_hex.as_deref() != Some(self.info_hash_v2.as_str())
            || meta.source
                != Some(format!(
                    "{}{}",
                    crate::backend::SWARM_INFO_SOURCE_PREFIX,
                    self.swarm_id.get(..16).ok_or_else(held)?
                ))
            || self.files().len() != layout.spans.len()
            || matches!(&self.holdings,Holdings::Pack{files} if files.len()<2)
        {
            return Err(held());
        }
        for f in self.files() {
            if !f.owner.strip_prefix("mycelium:").is_some_and(valid_id) || !valid_id(&f.object_id) {
                return Err(held());
            }
        }
        Ok(())
    }

    async fn catalog(
        &self,
        transport: &SwarmPeerTransport,
        meta: &TorrentMetainfo,
        layout: &Layout,
    ) -> Result<()> {
        let identity = &transport.for_handshake()?.identity;
        self.validate_for(&identity.swarm_id_hex(), &identity.member_id, meta, layout)?;
        let (hash, v2) = (self.info_hash_v1.clone(), self.info_hash_v2.clone());
        let (size, piece) = (layout.content_bytes, meta.piece_length);
        let mut files = Vec::with_capacity(layout.spans.len());
        for span in &layout.spans {
            let f = &meta.files[span.entry];
            let path = f.relative_path.to_str().ok_or_else(held)?.to_owned();
            files.push((path, f.length, hex::encode(f.pieces_root.ok_or_else(held)?)));
        }
        transport
            .catalog_db
            .call_conn(move |db| {
                let mut query = db
                    .prepare_cached(
                        "SELECT f.file_index,f.rel_path,f.length_bytes,f.pieces_root_hex
                FROM catalog_releases r JOIN catalog_release_files f USING(info_hash_v1)
                WHERE r.info_hash_v1=?1 AND r.info_hash_v2=?2 AND r.raw_info_sha256=?2
                  AND r.total_bytes=?3 AND r.piece_length=?4 AND r.quarantined_state='active'
                  AND r.file_count=?5 ORDER BY f.file_index",
                    )
                    .map_err(db_err)?;
                let mut rows = query
                    .query(params![hash, v2, size, piece, files.len()])
                    .map_err(db_err)?;
                for (index, (path, len, root)) in files.into_iter().enumerate() {
                    let row = rows.next().map_err(db_err)?.ok_or_else(held)?;
                    if row.get::<_, usize>(0).map_err(db_err)? != index
                        || row.get::<_, String>(1).map_err(db_err)? != path
                        || row.get::<_, u64>(2).map_err(db_err)? != len
                        || row.get::<_, String>(3).map_err(db_err)? != root
                    {
                        return Err(held());
                    }
                }
                if rows.next().map_err(db_err)?.is_some() {
                    return Err(held());
                }
                Ok(())
            })
            .await
            .map_err(|_| held())
    }

    async fn inspect(&self, client: &Client, meta: &TorrentMetainfo, spans: &[Span]) -> Result<()> {
        for &span in spans {
            let binding = self.files().get(span.catalog).ok_or_else(held)?;
            let obj = client.inspect(&binding.owner).await.map_err(|_| held())?;
            binding.check(&obj, meta, span)?;
        }
        Ok(())
    }
}

impl SwarmPeerTransport {
    /// A persisted managed job never falls back to local seed or fragment paths.
    /// The approval file must still have been supplied to this process.
    async fn approved<'a>(
        &'a self,
        stored: &str,
        meta: &TorrentMetainfo,
    ) -> Result<(&'a Client, &'a Approval)> {
        let sources = self.broker.as_ref().ok_or_else(held)?;
        let approval = sources
            .approvals
            .get(&meta.info_hash_v1_hex)
            .ok_or_else(held)?;
        if serde_json::from_str::<Approval>(stored).map_err(|_| held())? != *approval {
            return Err(held());
        }
        approval.catalog(self, meta, &Layout::new(meta)?).await?;
        if sources.client.health().await.map_err(|_| held())?.pool_id != approval.pool_id {
            return Err(held());
        }
        Ok((&sources.client, approval))
    }

    // A vanished binding invalidates this generation. Even if the same
    // object is rebound later, require the normal Resume and full recheck.
    // A late error on the old generation cannot pause a newer one.
    async fn serving_access<T>(
        &self,
        meta: &TorrentMetainfo,
        generation: &str,
        result: Result<T>,
    ) -> Result<T> {
        if result.is_err() {
            let hash = meta.info_hash_v1_hex.clone();
            let expected = generation.to_owned();
            self.swarm_db.call_conn(move |db|{
                db.execute(
                    "UPDATE swarm_staged_torrents
                     SET state='paused',generation=lower(hex(randomblob(16))),
                         verified_pieces=0, verified_map=NULL, peer_count=0,
                         last_error='Managed seed unavailable. Check storage and approval before retrying.'
                     WHERE info_hash_v1=?1 AND generation=?2 AND state='seeding' AND broker_seed IS NOT NULL",
                    params![hash,expected],
                ).map_err(db_err)?;
                Ok(())
            }).await?;
        }
        result
    }

    async fn pin_serving(
        &self,
        stored: &str,
        meta: &TorrentMetainfo,
        generation: &str,
        span: Span,
    ) -> Result<File> {
        let pinned = async {
            let (client, approval) = self.approved(stored, meta).await?;
            approval
                .files()
                .get(span.catalog)
                .ok_or_else(held)?
                .pin(client, meta, span)
                .await
        }
        .await;
        self.serving_access(meta, generation, pinned).await
    }

    async fn inspect_serving(
        &self,
        stored: &str,
        meta: &TorrentMetainfo,
        generation: &str,
        spans: &[Span],
    ) -> Result<()> {
        let check = async {
            let (client, approval) = self.approved(stored, meta).await?;
            approval.inspect(client, meta, spans).await
        }
        .await;
        self.serving_access(meta, generation, check).await
    }

    pub(super) async fn check_managed(
        &self,
        stored: &str,
        meta: &TorrentMetainfo,
        generation: &str,
    ) -> Result<()> {
        let layout = Layout::new(meta)?;
        self.inspect_serving(stored, meta, generation, &layout.spans)
            .await
    }

    pub(super) async fn managed_piece(
        &self,
        stored: &str,
        meta: &TorrentMetainfo,
        generation: &str,
        index: u32,
    ) -> Result<Vec<u8>> {
        // Invalid peer indexes are a request error. Never pause a valid seed for one.
        let span = Layout::new(meta)?.piece(index)?;
        let mut file = self.pin_serving(stored, meta, generation, span).await?;
        let read = meta.clone();
        let data = tokio::task::spawn_blocking(move || {
            read_piece(&mut file, &read, span, index).map(|(data, _)| data)
        })
        .await
        .map_err(|_| held())?;
        let piece = self.serving_access(meta, generation, data).await?;
        self.inspect_serving(stored, meta, generation, &[span])
            .await?;
        Ok(piece)
    }

    pub(super) async fn managed_proof(
        &self,
        stored: &str,
        meta: &TorrentMetainfo,
        generation: &str,
        indices: &[u32],
    ) -> Result<(Vec<String>, Vec<PosBlockProof>)> {
        if indices.is_empty()
            || indices.len() > MAX_POS_CHALLENGE_PIECES
            || indices.iter().collect::<BTreeSet<_>>().len() != indices.len()
        {
            return Err(held());
        }
        let layout = Layout::new(meta)?;
        let mut groups = BTreeMap::<usize, Vec<(usize, u32)>>::new();
        for (pos, &piece) in indices.iter().enumerate() {
            groups
                .entry(layout.piece(piece)?.catalog)
                .or_default()
                .push((pos, piece));
        }
        let mut files = Vec::with_capacity(groups.len());
        let mut selected = Vec::with_capacity(groups.len());
        for (id, group) in groups {
            let span = layout.spans[id];
            let fd = self.pin_serving(stored, meta, generation, span).await?;
            selected.push(span);
            files.push((span, group, fd));
        }
        let read = meta.clone();
        let result = tokio::task::spawn_blocking(move || {
            let mut replies = Vec::new();
            for (span, group, mut fd) in files {
                let pieces: Vec<_> = group.iter().map(|&(_, i)| i).collect();
                let (digests, proofs) = if read.files.len() == 1 {
                    pos_proof::answer_pinned(&mut fd, &read, &pieces)?
                } else {
                    pos_proof::answer_file_pinned(&mut fd, &read, span.entry, span.first, &pieces)?
                };
                if proofs.len() != group.len() || digests.len() != group.len() {
                    return Err(held());
                }
                for ((pos, _), pair) in group.into_iter().zip(digests.into_iter().zip(proofs)) {
                    replies.push((pos, pair));
                }
            }
            replies.sort_unstable_by_key(|r| r.0);
            Ok(replies.into_iter().map(|(_, pair)| pair).unzip())
        })
        .await
        .map_err(|_| held())?;
        let answer = self.serving_access(meta, generation, result).await?;
        self.inspect_serving(stored, meta, generation, &selected)
            .await?;
        Ok(answer)
    }

    pub(super) async fn recheck_managed(
        &self,
        stored: String,
        meta: TorrentMetainfo,
        generation: String,
    ) -> Result<(u32, u32, u64)> {
        let hash = meta.info_hash_v1_hex.clone();
        let size = meta.total_size;
        let count = u32::try_from(meta.pieces_v1.len()).map_err(|_| held())?;
        let verified = async {
            let layout = Layout::new(&meta)?;
            let (client, approval) = self.approved(&stored, &meta).await?;
            // One descriptor and one piece buffer at a time even for a
            // large season. Padding belongs to v1 only, never to the digest.
            let scan = Arc::new(meta.clone());
            for &span in &layout.spans {
                let binding = &approval.files()[span.catalog];
                let mut file = binding.pin(client, &meta, span).await?;
                let read = Arc::clone(&scan);
                let actual = tokio::task::spawn_blocking(move || -> Result<String> {
                    let mut digest = Sha256::new();
                    for i in span.first..span.end {
                        let (data, n) = read_piece(&mut file, &read, span, i)?;
                        digest.update(&data[..n]);
                    }
                    Ok(hex::encode(digest.finalize()))
                })
                .await
                .map_err(|_| held())??;
                if actual != binding.sha256 {
                    return Err(held());
                }
            }
            let (client, approval) = self.approved(&stored, &meta).await?;
            approval.inspect(client, &meta, &layout.spans).await
        }
        .await
        .is_ok();
        let bits = if verified {
            Some(Bitfield::full(count as usize).as_bytes().to_vec())
        } else {
            None
        };
        let updated = self.swarm_db.call_conn(move |db| {
            db.execute("UPDATE swarm_staged_torrents SET state=?4,verified_pieces=?5,verified_map=?6,last_error=?7
                WHERE info_hash_v1=?1 AND generation=?2 AND broker_seed=?3 AND state='verifying'
                AND (SELECT cryo=0 FROM swarm_controls WHERE singleton=1)",
                params![hash,generation,stored,if verified {"seeding"} else {"paused"}, if verified {count} else {0},
                bits,(!verified).then_some("Managed seed unavailable. Check storage and approval before retrying.")]).map_err(db_err)
        }).await?;
        if updated != 1 || !verified {
            return Err(held());
        }
        Ok((count, count, size))
    }
}

fn read_piece(
    file: &mut File,
    meta: &TorrentMetainfo,
    span: Span,
    index: u32,
) -> Result<(Vec<u8>, usize)> {
    let offset = span.offset(index, meta.piece_length)?;
    let wire_len = expected_piece_len(meta, index);
    let len = meta.files[span.entry]
        .length
        .checked_sub(offset)
        .ok_or_else(held)?
        .min(meta.piece_length);
    if len == 0 || len > wire_len {
        return Err(held());
    }
    let mut bytes = vec![0; usize::try_from(wire_len).map_err(|_| held())?];
    let actual = usize::try_from(len).map_err(|_| held())?;
    file.seek(SeekFrom::Start(offset)).map_err(|_| held())?;
    file.read_exact(&mut bytes[..actual]).map_err(|_| held())?;
    partial::verify(meta, index, &bytes).map_err(|_| held())?;
    Ok((bytes, actual))
}

#[cfg(unix)]
fn private_input(dir: &Path, name: &str, max: u64) -> Result<Vec<u8>> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let uid = tokio::net::UnixStream::pair()?.0.peer_cred()?.uid();
    if !dir.is_absolute() || dir.canonicalize()? != dir {
        return Err(held());
    }
    monarr_storage::payload::guard_legacy_path(dir)?;
    let parent = dir.symlink_metadata()?;
    if !parent.is_dir() || parent.uid() != uid || parent.mode() & 0o077 != 0 {
        return Err(held());
    }
    let path = dir.join(name);
    let file = File::options()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as _)
        .open(path)?;
    let stat = file.metadata()?;
    if !stat.is_file()
        || stat.nlink() != 1
        || stat.uid() != uid
        || stat.mode() & 0o077 != 0
        || stat.len() > max
    {
        return Err(held());
    }
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(held());
    }
    Ok(bytes)
}

#[cfg(unix)]
impl crate::SwarmModule {
    /// Explicit operator opt-in. The directory supplies a private approvals.json
    /// and one private .torrent per approved hash. Never start a download or
    /// resume a paused job. Resume/Recheck must pass full verification first.
    pub async fn stage_broker_seeds(
        &self,
        transport: &mut SwarmPeerTransport,
        socket: &Path,
        dir: &Path,
    ) -> Result<usize> {
        if self.paths().root() != transport.paths.root()
            || !socket.is_absolute()
            || transport.broker.is_some()
        {
            return Err(held());
        }
        let list: Vec<Approval> =
            serde_json::from_slice(&private_input(dir, "approvals.json", 1024 * 1024)?)
                .map_err(|_| held())?;
        let mut sources = Sources {
            client: Client::new(socket),
            approvals: BTreeMap::new(),
        };
        for a in list {
            if validate_info_hash_v1(&a.info_hash_v1)? != a.info_hash_v1
                || sources
                    .approvals
                    .insert(a.info_hash_v1.clone(), a)
                    .is_some()
            {
                return Err(held());
            }
        }
        let _guard = self.ingest_lock.lock().await;
        // A season pack or reissue can contain the same file under unrelated
        // torrent hashes. Keep all legacy acquisitions out of this profile.
        if std::fs::read_dir(self.paths().seeds_dir())?
            .next()
            .is_some()
        {
            return Err(held());
        }
        transport.swarm_db.reserve_broker_profile().await?;
        for (hash, approval) in &sources.approvals {
            let raw = private_input(dir, &format!("{hash}.torrent"), 16 * 1024 * 1024)?;
            let meta = validate_swarm_metainfo(&raw, &transport.bt_cfg)?;
            let layout = Layout::new(&meta)?;
            approval.catalog(transport, &meta, &layout).await?;
            let pool = sources.client.health().await.map_err(|_| held())?;
            if pool.pool_id != approval.pool_id {
                return Err(held());
            }
            approval
                .inspect(&sources.client, &meta, &layout.spans)
                .await?;
            let encoded = serde_json::to_string(approval).map_err(|_| held())?;
            let torrents = transport.paths.torrents_dir();
            let seed = transport.paths.seeds_dir().join(hash);
            transport.swarm_db.call_conn(move|conn| {
                let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
                let ih=&meta.info_hash_v1_hex;
                let v2=meta.info_hash_v2_hex.as_deref().ok_or_else(held)?;
                // Reject legacy jobs and orphaned paths even if their bytes seem to match.
                if !matches!(seed.symlink_metadata(),Err(e) if e.kind()==std::io::ErrorKind::NotFound) {
                    return Err(held());
                }
                let existing:Option<bool>=tx.query_row(
                    "SELECT info_hash_v1=?1 AND info_hash_v2=?2 AND broker_seed IS ?3 AND total_bytes=?4 AND total_pieces=?5
                     FROM swarm_staged_torrents WHERE info_hash_v1=?1 OR info_hash_v2=?2",
                    params![ih,v2,encoded,meta.total_size,meta.pieces_v1.len()],|r|r.get(0)).optional().map_err(db_err)?;
                match existing {
                    Some(true)=> {
                        if crate::backend::files::read_torrent(&torrents,ih)? != raw {return Err(held());}
                    }
                    Some(false)=>return Err(held()),
                    None=>{
                        let n=tx.execute("INSERT INTO swarm_staged_torrents(info_hash_v1,info_hash_v2,total_bytes,added_at,state,total_pieces,generation,broker_seed)
                            SELECT ?1,?2,?3,unixepoch(),'paused',?4,lower(hex(randomblob(16))),?5 FROM swarm_controls WHERE singleton=1 AND cryo=0",
                            params![ih,v2,meta.total_size,meta.pieces_v1.len(),encoded]).map_err(db_err)?;
                        if n!=1 {return Err(held());}
                        let dest=torrents.join(format!("{ih}.torrent"));
                        monarr_storage::payload::guard_legacy_path(&dest)?;
                        match dest.symlink_metadata(){
                            Ok(_) if crate::backend::files::read_torrent(&torrents,ih)?==raw=>(),
                            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{
                                crate::ingest::persist_swarm_torrent_0600(&torrents,ih,&raw)?;
                            }
                            _=>return Err(held()),
                        }
                    }
                }
                tx.commit().map_err(db_err)
            }).await?;
        }
        let n = sources.approvals.len();
        transport.broker = Some(sources);
        Ok(n)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn inline_receipts_remain_exact_and_cannot_mix_with_pack_bindings() {
        let legacy = r#"{"swarm_id":"s","member_id":"m","pool_id":"p","owner":"o","object_id":"i","device":7,"inode":8,"sha256":"d","info_hash_v1":"1","info_hash_v2":"2"}"#;
        let parsed: Approval = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.files().len(), 1);
        assert_eq!(serde_json::to_string(&parsed).unwrap(), legacy);
        let mut mixed = serde_json::to_value(&parsed).unwrap();
        mixed["files"] = serde_json::json!([parsed.files()[0], parsed.files()[0]]);
        assert!(serde_json::from_value::<Approval>(mixed).is_err());
        let mut extra = serde_json::to_value(&parsed).unwrap();
        extra["path"] = serde_json::json!("/unapproved");
        assert!(serde_json::from_value::<Approval>(extra).is_err());
    }

    #[tokio::test]
    async fn broker_seed_approval_is_private_bounded_and_unaliased() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let name = "approvals.json";
        let file = dir.join(name);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&file, b"[]").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(private_input(&dir, name, 2).unwrap(), b"[]");
        assert!(private_input(&dir, name, 1).is_err());
        symlink(&file, dir.join("shortcut")).unwrap();
        assert!(private_input(&dir, "shortcut", 2).is_err());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(private_input(&dir, name, 2).is_err());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(private_input(&dir, name, 2).is_err());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(&file, dir.join("alias")).unwrap();
        assert!(private_input(&dir, name, 2).is_err());
    }
}
