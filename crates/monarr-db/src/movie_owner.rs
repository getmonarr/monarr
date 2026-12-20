//! The scope survives daemon restarts. The claim survives even a rejected,
//! interrupted or removed attempt. Reconciliation precedes any second grant.
use crate::{Database, TorrentAttempt};
use monarr_core::{
    movie_owner::{self, denied, MovieClaim, MovieOwner, CLAIM_KEY, OWNER_KEY},
    MonarrError, Result, TransferInfo,
};
use rusqlite::{params, OptionalExtension, Transaction};

fn sql(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn saved<T: serde::de::DeserializeOwned>(tx: &Transaction<'_>, key: &str) -> Result<Option<T>> {
    tx.query_row(
        "SELECT value_json FROM kv_settings WHERE key=?1",
        [key],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(sql)?
    .map(|v| serde_json::from_str(&v).map_err(|_| denied()))
    .transpose()
}

fn validate_target(tx: &Transaction<'_>, o: &MovieOwner) -> Result<()> {
    let root = o.root.to_str().ok_or_else(denied)?;
    let path = o.save_path.to_str().ok_or_else(denied)?;
    let exact:bool=tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM catalog_items WHERE id=?1 AND kind='movie' AND rtrim(root_path,'/')=rtrim(?2,'/'))
         AND NOT EXISTS(SELECT 1 FROM catalog_items WHERE root_path<>'' AND id<>?1
             AND (instr(rtrim(root_path,'/')||'/',rtrim(?2,'/')||'/')=1 OR instr(rtrim(?2,'/')||'/',rtrim(root_path,'/')||'/')=1))
         AND NOT EXISTS(SELECT 1 FROM catalog_items WHERE root_path<>''
             AND (instr(rtrim(root_path,'/')||'/',rtrim(?3,'/')||'/')=1 OR instr(rtrim(?3,'/')||'/',rtrim(root_path,'/')||'/')=1))
         AND NOT EXISTS(SELECT 1 FROM external_ids a JOIN external_ids b
             ON lower(a.scheme)=lower(b.scheme) AND a.value=b.value
             WHERE a.catalog_item_id=?1 AND b.catalog_item_id<>?1 AND lower(a.scheme) IN ('tmdb','imdb') AND a.value<>'')",
        params![o.item_id,root,path],|row|row.get(0)).map_err(sql)?;
    if !exact {
        return Err(denied());
    }
    Ok(())
}

fn enroll(tx: &Transaction<'_>, scope: Option<&MovieOwner>) -> Result<()> {
    let prior = saved::<MovieOwner>(tx, OWNER_KEY)?;
    let claim = saved::<MovieClaim>(tx, CLAIM_KEY)?;
    if prior.is_some() && prior.as_ref() != scope
        || claim
            .as_ref()
            .is_some_and(|c| Some(&c.owner) != prior.as_ref())
    {
        return Err(denied());
    }
    let Some(o) = scope else { return Ok(()) };
    validate_target(tx, o)?;
    if claim.is_none() && o.selection == movie_owner::MovieSelection::Missing {
        missing_only(tx, o)?;
    }
    if let Some(c) = &claim {
        let found: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM torrent_attempts WHERE job_id=?1
            AND driver='qbittorrent' AND instance_id=?2 AND category=?3 AND info_hash=?4
            AND json_extract(target_json,'$.catalog_item_id')=?5)",
                params![c.job_id, o.instance_id, o.category, c.info_hash, o.item_id],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if !found {
            return Err(denied());
        }
    }
    let other: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM torrent_attempts WHERE ended_at IS NULL
        AND (category=?1 COLLATE NOCASE OR json_extract(target_json,'$.catalog_item_id')=?2)
        AND job_id IS NOT ?3)",
            params![o.category, o.item_id, claim.as_ref().map(|c| &c.job_id)],
            |row| row.get(0),
        )
        .map_err(sql)?;
    if other {
        return Err(denied());
    }
    if prior.is_none() {
        Database::set_kv_tx(
            tx,
            OWNER_KEY,
            &serde_json::to_value(o).map_err(|_| denied())?,
        )?;
    }
    Ok(())
}

impl Database {
    /// Called before launching any acquisition workers, including after a restart.
    pub async fn enroll_movie_owner(&self) -> Result<()> {
        let scope = movie_owner::current()?;
        if let Some(o) = scope {
            o.check_dirs()?;
        }
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(sql)?;
            enroll(&tx, scope)?;
            tx.commit().map_err(sql)
        })
        .await
    }
}

fn missing_only(tx: &Transaction<'_>, o: &MovieOwner) -> Result<()> {
    let clear: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM catalog_items WHERE id=?1 AND monitored=1 AND lower(status) NOT IN ('retired','unmonitored','available'))
         AND NOT EXISTS(SELECT 1 FROM media_files WHERE catalog_item_id=?1 OR instr(rtrim(path,'/')||'/',rtrim(?2,'/')||'/')=1)
         AND NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE catalog_item_id=?1)
         AND NOT EXISTS(SELECT 1 FROM transfer_file_bindings WHERE catalog_item_id=?1)
         AND NOT EXISTS(SELECT 1 FROM postprocess_jobs WHERE catalog_item_id=?1)
         AND NOT EXISTS(SELECT 1 FROM grab_history WHERE catalog_item_id=?1)",
        params![o.item_id, o.root.to_str().ok_or_else(denied)?], |r|r.get(0)
    ).map_err(sql)?;
    if !clear {
        return Err(denied());
    }
    Ok(())
}

pub(crate) fn claim(tx: &Transaction<'_>, o: &MovieOwner, job_id: &str, hash: &str) -> Result<()> {
    let hash = hash.trim().to_ascii_lowercase();
    if saved::<MovieOwner>(tx, OWNER_KEY)?.as_ref() != Some(o)
        || saved::<MovieClaim>(tx, CLAIM_KEY)?.is_some()
    {
        return Err(denied());
    }
    validate_target(tx, o)?;
    if o.selection == movie_owner::MovieSelection::Missing {
        missing_only(tx, o)?;
    }
    let eligible:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM catalog_items WHERE id=?1 AND monitored=1
       AND lower(status) NOT IN ('retired','unmonitored')) AND NOT EXISTS(
       SELECT 1 FROM torrent_attempts WHERE ended_at IS NULL AND (category=?2 COLLATE NOCASE OR lower(info_hash)=?3
         OR json_extract(target_json,'$.catalog_item_id')=?1))
       AND NOT EXISTS(SELECT 1 FROM transfer_bindings b JOIN transfer_resolution_holds h
          ON h.source='binding' AND h.row_key=b.id WHERE b.catalog_item_id=?1 OR lower(b.info_hash)=?3)",
       params![o.item_id,o.category,&hash],|r|r.get(0)).map_err(sql)?;
    if !eligible {
        return Err(denied());
    }
    let record = MovieClaim {
        owner: o.clone(),
        job_id: job_id.into(),
        info_hash: hash,
    };
    tx.execute(
        "INSERT INTO kv_settings(key,value_json,updated_at) VALUES(?1,?2,?3)",
        params![
            CLAIM_KEY,
            serde_json::to_string(&record).map_err(|_| denied())?,
            chrono::Utc::now().to_rfc3339()
        ],
    )
    .map_err(sql)?;
    Ok(())
}

pub(crate) fn receipt(
    tx: &Transaction<'_>,
    attempt: &TorrentAttempt,
    info: &TransferInfo,
) -> Result<()> {
    let Some(o) = movie_owner::current()? else {
        return Ok(());
    };
    let stored = saved::<MovieClaim>(tx, CLAIM_KEY)?;
    let reserved = info.category.as_deref().is_some_and(|c| o.reserved(c))
        || info.save_path.starts_with(&o.save_path);
    if let Some(c) = stored.filter(|c| {
        c.job_id == attempt.job_id || c.info_hash.eq_ignore_ascii_case(&attempt.info_hash)
    }) {
        if &c.owner != o
            || c.job_id != attempt.job_id
            || c.info_hash != attempt.info_hash
            || info.instance_id != o.instance_id
            || info.category.as_ref() != Some(&o.category)
            || info.save_path != o.save_path
            || !info.tags.contains(&attempt.marker())
        {
            return Err(denied());
        }
    } else if reserved {
        return Err(denied());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn scope_is_sticky_and_claim_is_consumed_once() -> Result<()> {
        let db = Database::open_in_memory()?;
        db.with_conn(|conn| {
            let tx = conn.transaction().map_err(sql)?;
            let mut o = MovieOwner {
                selection: movie_owner::MovieSelection::Missing,
                item_id: "item".into(), root: "/movies/id".into(), instance_id: "qbittorrent".into(),
                category: "reserved".into(), save_path: "/jobs/id".into(), generation: "a".repeat(32)
            };
            tx.execute("INSERT INTO catalog_items(id,kind,title,monitored,status,root_path,created_at,updated_at)
             VALUES('item','movie','first',1,'active','/movies/id','t','t')",[]).map_err(sql)?;
            enroll(&tx,Some(&o))?;
            assert!(enroll(&tx,None).is_err());
            o.generation = "b".repeat(32);
            assert!(enroll(&tx,Some(&o)).is_err());
            o.generation = "a".repeat(32);
            enroll(&tx,Some(&o))?;
            tx.execute("INSERT INTO catalog_items(id,kind,title,monitored,status,root_path,created_at,updated_at)
             VALUES('other','movie','second',1,'active','/movies/id/sub','t','t')",[]).map_err(sql)?;
            assert!(claim(&tx,&o,"job","hash").is_err());
            tx.execute("DELETE FROM catalog_items WHERE id='other'",[]).map_err(sql)?;
            claim(&tx,&o,"job","hash")?;
            assert_eq!(saved::<MovieClaim>(&tx,CLAIM_KEY)?.unwrap().owner,o);
            assert!(claim(&tx,&o,"other","hash2").is_err());
            assert!(enroll(&tx,Some(&o)).is_err(), "orphaned claim must stop startup");
            Ok(())
        }).await
    }
}
