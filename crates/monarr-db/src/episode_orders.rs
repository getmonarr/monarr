//! Explicitly reviewed release orders for retained seasons. This can only
//! reserve episodes. It never transfers file ownership or grants write access.
use monarr_core::{MonarrError, Result};
use ring::digest::{Context, SHA256};
use rusqlite::{Connection, OptionalExtension};
use std::collections::BTreeSet;

fn db_err(err: rusqlite::Error) -> MonarrError {
    MonarrError::Database(err.to_string())
}

fn pack_nodes(
    conn: &Connection,
    item: &str,
    binding: &str,
    expected: &str,
) -> Result<Option<Vec<String>>> {
    let mut digest = Context::new(&SHA256);
    let mut nodes = BTreeSet::new();
    let mut stmt = conn
        .prepare_cached(include_str!("episode_order.sql"))
        .map_err(db_err)?;
    let mut rows = stmt.query([binding, item]).map_err(db_err)?;
    while let Some(row) = rows.next().map_err(db_err)? {
        let evidence: String = row.get(0).map_err(db_err)?;
        digest.update(evidence.as_bytes());
        digest.update(b"\n");
        if !nodes.insert(row.get::<_, String>(1).map_err(db_err)?) {
            return Ok(None);
        }
    }
    let hash: String = digest
        .finish()
        .as_ref()
        .iter()
        .map(|v| format!("{v:02x}"))
        .collect();
    Ok((nodes.len() >= 2 && hash == expected).then(|| nodes.into_iter().collect()))
}

/// A matching order can explain a filename difference. It can never explain
/// two physical files claiming the same episode.
pub fn verified(conn: &Connection, item: &str, binding: &str) -> Result<bool> {
    let Some(orders) = crate::video_reservations::pinned_episode_orders(conn)? else {
        return Ok(false);
    };
    let Some(hash) = orders
        .get(item)
        .and_then(|m| m.get(binding))
        .and_then(|v| v.as_str())
    else {
        return Ok(false);
    };
    Ok(pack_nodes(conn, item, binding, hash)?.is_some())
}

/// None holds the entire series. The independent marker keeps a lost
/// environment pin or stale review from silently re-enabling acquisition.
pub(crate) fn reserved(conn: &Connection, item: &str) -> Result<Option<Vec<String>>> {
    let marker: Option<String> = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key='guardian.episode_order.v1.'||?1",
            [item],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;
    let Some(marker) = marker else {
        return Ok(Some(Vec::new()));
    };
    let Some(orders) = crate::video_reservations::pinned_episode_orders(conn)? else {
        return Ok(None);
    };
    let Some(packs) = orders.get(item).and_then(|v| v.as_object()) else {
        return Ok(None);
    };
    if packs.is_empty()
        || serde_json::from_str::<serde_json::Value>(&marker)
            .ok()
            .as_ref()
            != orders.get(item)
    {
        return Ok(None);
    }
    let mut all = BTreeSet::new();
    for (binding, digest) in packs {
        let Some(nodes) = pack_nodes(conn, item, binding, digest.as_str().unwrap_or_default())?
        else {
            return Ok(None);
        };
        for node in nodes {
            if !all.insert(node) {
                return Ok(None);
            }
        }
    }
    Ok(Some(all.into_iter().collect()))
}
