//! Local, resumable repair of a stopped torrent with every piece on disk.
use super::*;
use crate::peer_transport::assembly::{self, Assembly};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};

const CHANGED: &str = "The transfer changed. Refresh File repairs and check its current state.";
const PARTS: &str =
    "Some saved pieces are missing or incomplete. Recheck the transfer before resuming.";
const BUSY: &str = "Another rebuild is running. Check File repairs again when it finishes.";

fn receipt(conn: &rusqlite::Connection, hash: &str, basis: &str) -> Result<Option<Value>> {
    conn.query_row("SELECT id,state FROM swarm_file_repairs WHERE info_hash_v1=?1 AND basis=?2
        AND NOT EXISTS (SELECT 1 FROM swarm_broker_seed_reservations WHERE info_hash_v1=?1)",
        params![hash,basis],|r|Ok(json!({"operation_id":r.get::<_,String>(0)?,"repair_status":r.get::<_,String>(1)?,"existing":true})))
        .optional().map_err(stage_db_error)
}

impl MonarrSwarmBackend {
    pub(crate) async fn file_repairs(&self) -> Result<Value> {
        // A normal completed torrent has no saved parts. Avoid reading every
        // torrent on the standing screen or showing routine paused transfers.
        let (frozen,rows)=self.swarm_db.call_conn(|conn|{
            let frozen:bool=conn.query_row("SELECT cryo FROM swarm_controls WHERE singleton=1",[],|r|r.get(0)).map_err(stage_db_error)?;
            let mut stmt=conn.prepare(
                "SELECT t.info_hash_v1,t.generation,t.state,r.id,r.state,t.last_error
                 FROM swarm_staged_torrents t LEFT JOIN swarm_file_repairs r
                 ON r.id=(SELECT id FROM swarm_file_repairs WHERE info_hash_v1=t.info_hash_v1 ORDER BY updated_at DESC,rowid DESC LIMIT 1)
                 WHERE t.broker_seed IS NULL AND t.verified_pieces=t.total_pieces AND t.total_pieces>0
                 AND (t.state IN ('error','paused') OR (r.state='running' AND r.id=t.generation))
                 ORDER BY r.state='running' DESC, t.added_at DESC,t.info_hash_v1").map_err(stage_db_error)?;
            let rows=stmt.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,
                r.get::<_,String>(2)?,r.get::<_,Option<String>>(3)?,r.get::<_,Option<String>>(4)?,r.get::<_,Option<String>>(5)?)))
                .map_err(stage_db_error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(stage_db_error)?;
            Ok((frozen,rows))
        }).await?;
        let cfg = self.bt_cfg.clone();
        let paths = self.paths.clone();
        tokio::task::spawn_blocking(move ||{
            let busy=rows.iter().any(|r|r.4.as_deref()==Some("running"));
            let mut entries=Vec::new();
            for (hash,generation,state,id,status,err) in rows {
                let current=id.as_ref()==Some(&generation);
                let metadata=files::metadata(&paths.torrents_dir(),&hash,&cfg).ok();
                let ready=metadata.as_ref().and_then(|meta|assembly::rebuildable(&paths.seeds_dir(),&hash,meta).unwrap_or(Some(false)));
                if ready.is_none() && !current && status.as_deref()!=Some("interrupted"){continue;}
                let name=metadata.map(|meta|
                    meta.name.chars().filter(|c|!c.is_control()).take(200).collect::<String>());
                let available=ready==Some(true) && state!="verifying" && !(current && status.as_deref()==Some("finished"));
                let note=if ready==Some(false){Some(assembly::HOLD.to_string())}else if current && status.as_deref()==Some("failed"){err}else{None};
                entries.push(json!({"info_hash":hash,"generation":generation,"name":name,"state":state,
                    "repair_status":status,"operation_id":id,"message":note,"can_rebuild":available && !frozen && !busy}));
            }
            Ok(json!({"repairs":entries,"frozen":frozen,"busy":busy}))
        }).await.map_err(|_| MonarrError::Internal("Could not read Mycelium repairs.".into()))?
    }

    pub(crate) async fn rebuild_files(
        self: &Arc<Self>,
        hash: &str,
        generation: &str,
        dry: bool,
    ) -> Result<Value> {
        let hash = hash.to_owned();
        let basis = generation.to_owned();
        let key = hash.clone();
        let expected = basis.clone();
        let (old,stored)=self.swarm_db.call_conn(move |conn|{
            if let Some(r)=receipt(conn,&key,&expected)?{return Ok((Some(r),None));}
            let row=conn.query_row("SELECT info_hash_v2,total_pieces,total_bytes FROM swarm_staged_torrents
                WHERE info_hash_v1=?1 AND generation=?2 AND broker_seed IS NULL
                AND state IN ('paused','error') AND total_pieces>0
                AND verified_pieces=total_pieces AND (SELECT cryo=0 FROM swarm_controls WHERE singleton=1)",
                params![key,expected], |r|Ok((r.get::<_,String>(0)?,r.get::<_,u64>(1)?,r.get::<_,u64>(2)?)))
                .optional().map_err(stage_db_error)?;
            Ok((None,row))
        }).await?;
        if let Some(old) = old {
            return Ok(old);
        }
        let Some((v2, total, size)) = stored else {
            return Err(MonarrError::Policy(CHANGED.into()));
        };
        let paths = self.paths.clone();
        let key = hash.clone();
        let cfg = self.bt_cfg.clone();
        let (meta, preview) = tokio::task::spawn_blocking(move || {
            let meta = files::metadata(&paths.torrents_dir(), &key, &cfg)?;
            if meta.info_hash_v2_hex != Some(v2)
                || meta.pieces_v1.len() as u64 != total
                || meta.total_size != size
            {
                return Err(MonarrError::Policy(CHANGED.into()));
            }
            let seeds = paths.seeds_dir();
            match assembly::rebuildable(&seeds, &key, &meta)? {
                Some(true) => {}
                Some(false) => return Err(MonarrError::Policy(assembly::HOLD.into())),
                None => return Err(MonarrError::Policy(PARTS.into())),
            }
            let count = meta.files.iter().filter(|f| !f.is_padding).count();
            // Publishing only adds hard links. Payload storage already exists.
            let required = 0u64;
            let disk = monarr_storage::StorageEngine::disk_space(&seeds);
            let free =
                (disk.accessible && disk.total_space_bytes > 0).then_some(disk.free_space_bytes);
            let enough = free.is_some_and(|n| n > 0);
            let preview = json!({"name":meta.name,"destination":seeds.join(&key),"file_count":count,
                "required_bytes":required,"free_bytes":free,"can_rebuild":enough});
            Ok((meta, preview))
        })
        .await
        .map_err(|_| MonarrError::Internal("Could not check the saved pieces.".into()))??;
        if dry {
            return Ok(preview);
        }
        if preview["can_rebuild"] != true {
            return Err(MonarrError::Policy(
                "Check free space in the Mycelium seed folder before rebuilding.".into(),
            ));
        }
        // Carry the claim through to worker registration even if the HTTP request
        // is cancelled while the write is in the SQLite queue.
        let backend = Arc::clone(self);
        tokio::spawn(async move { backend.start_repair(hash, basis, meta).await })
            .await
            .map_err(|_| {
                MonarrError::Internal("Refresh File repairs to check the result.".into())
            })?
    }

    async fn start_repair(
        self: Arc<Self>,
        hash: String,
        basis: String,
        meta: TorrentMetainfo,
    ) -> Result<Value> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let op = id.clone();
        let key = hash.clone();
        let mut slots = self.in_flight.lock().await;
        if self.stop.is_cancelled() {
            return Err(MonarrError::Policy(CHANGED.into()));
        }
        let existing=self.swarm_db.call_conn(move |conn|{
            let tx=conn.transaction().map_err(stage_db_error)?;
            if let Some(old)=receipt(&tx,&key,&basis)?{return Ok(Some(old));}
            if tx.query_row("SELECT EXISTS(SELECT 1 FROM swarm_file_repairs WHERE state='running')",[],|r|r.get::<_,bool>(0)).map_err(stage_db_error)? {
                return Err(MonarrError::Policy(BUSY.into()));
            }
            let n=tx.execute("UPDATE swarm_staged_torrents SET state='verifying',generation=?3,last_error=NULL
                WHERE info_hash_v1=?1 AND generation=?2 AND broker_seed IS NULL
                AND state IN ('paused','error') AND total_pieces>0
                AND verified_pieces=total_pieces AND (SELECT cryo=0 FROM swarm_controls WHERE singleton=1)",
                params![key,basis,op]).map_err(stage_db_error)?;
            if n!=1{return Err(MonarrError::Policy(CHANGED.into()));}
            tx.execute("INSERT INTO swarm_file_repairs(id,basis,info_hash_v1,state,updated_at) VALUES(?1,?2,?3,'running',unixepoch())",
                params![op,basis,key]).map_err(stage_db_error)?;
            tx.commit().map_err(stage_db_error)?;
            Ok(None)
        }).await?;
        if let Some(old) = existing {
            return Ok(old);
        }
        let cancel = self.stop.child_token();
        if let Some((_, previous)) = slots.insert(hash.clone(), (id.clone(), cancel.clone())) {
            previous.cancel();
        }
        drop(slots);
        let job = Assembly::new(self.paths.seeds_dir(), &hash, meta, &id, cancel, true);
        let result = json!({"operation_id":id,"repair_status":"running","existing":false});
        tokio::spawn(async move {
            let outcome = job.run(&self.swarm_db).await;
            if !matches!(outcome, Ok(true)) {
                let key = hash.clone();
                let op = id.clone();
                let message=match outcome {
                    Err(MonarrError::Transfer{message,..}) if message.starts_with("An existing file")=>message,
                    _=>"Could not rebuild files. Check disk space and the seed folder, then recheck the saved pieces.".into()
                };
                let _ = self
                    .swarm_db
                    .call_conn(move |conn| {
                        let tx = conn.transaction().map_err(stage_db_error)?;
                        tx.execute(
                            "UPDATE swarm_staged_torrents SET state='error',last_error=?3
                        WHERE info_hash_v1=?1 AND generation=?2 AND broker_seed IS NULL AND state='verifying'",
                            params![key, op, message],
                        )
                        .map_err(stage_db_error)?;
                        tx.execute(
                            "UPDATE swarm_file_repairs SET state='failed',updated_at=unixepoch()
                        WHERE id=?1 AND state='running'",
                            [op],
                        )
                        .map_err(stage_db_error)?;
                        tx.commit().map_err(stage_db_error)
                    })
                    .await;
            }
            let mut slots = self.in_flight.lock().await;
            if slots.get(&hash).is_some_and(|(current, _)| *current == id) {
                slots.remove(&hash);
            }
        });
        Ok(result)
    }
}
