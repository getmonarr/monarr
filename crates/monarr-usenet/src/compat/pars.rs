//! NZBGet parity holds are scheduling hints only. A subject cannot establish
//! that a payload is optional, validated or ready to import.
use super::super::JobRecord;
use monarr_db::UsenetQueueIdentity;
use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Index,
    Volume,
}

fn classify(name: &str) -> Option<Kind> {
    let name = name.trim().to_ascii_lowercase();
    let stem = name.strip_suffix(".par2")?;
    if stem.is_empty() {
        return None;
    }
    if let Some((_, range)) = stem.rsplit_once(".vol") {
        if let Some((start, count)) = range.split_once(['+', '-']) {
            if [start, count]
                .iter()
                .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            {
                return Some(Kind::Volume);
            }
        }
    }
    Some(Kind::Index)
}

fn subject_kind(subject: &str) -> Option<Kind> {
    // Prefer one explicitly quoted filename. Avoid inferring a PAR from
    // arbitrary words in the subject or a second quoted name.
    if let Some((_, tail)) = subject.split_once('"') {
        let (name, rest) = tail.split_once('"')?;
        if rest.contains('"') {
            return None;
        }
        return classify(name);
    }
    let subject = subject.trim();
    let Some((name, suffix)) = subject.rsplit_once(" yEnc") else {
        return classify(subject);
    };
    if suffix.is_empty() {
        return classify(name);
    }
    let part = suffix
        .trim_start()
        .strip_prefix('(')
        .and_then(|part| part.strip_suffix(')'))
        .and_then(|part| part.split_once('/'));
    if suffix.starts_with(char::is_whitespace)
        && part.is_some_and(|(n, total)| {
            [n, total]
                .iter()
                .all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        })
    {
        return classify(name);
    }
    classify(subject)
}

/// Resolve every requested ID before changing a hold. A group command skips
/// finished files. An explicit file command on a stale ID fails atomically.
pub(super) fn select(
    rec: &JobRecord,
    owner: &UsenetQueueIdentity,
    files: Option<&BTreeSet<i32>>,
    extra_only: bool,
) -> Option<BTreeSet<i32>> {
    let mut found = 0;
    let mut selected = BTreeSet::new();
    let mut has_index = false;
    let mut smallest = None;
    for &idx in &rec.file_order {
        let id = i32::try_from(owner.first_file_id.checked_add(idx as i64)?).ok()?;
        if files.is_some_and(|ids| !ids.contains(&id)) {
            continue;
        }
        let state = &rec.file_states[idx];
        if state.finalized {
            if files.is_some() {
                return None;
            }
            continue;
        }
        found += 1;
        // Once a segment arrives, the decoded name is authoritative.
        let kind = match &state.sanitized_name {
            Some(name) => classify(name),
            None => subject_kind(&rec.doc.files[idx].subject),
        };
        match kind {
            None => continue,
            Some(Kind::Index) if extra_only => {
                has_index = true;
                continue;
            }
            Some(Kind::Volume) if extra_only => {
                if smallest.is_none_or(|(bytes, _)| state.expected_size < bytes) {
                    smallest = Some((state.expected_size, id));
                }
            }
            _ => {}
        }
        selected.insert(id);
    }
    if files.is_some_and(|ids| ids.len() != found) {
        return None;
    }
    if !has_index {
        if let Some((_, keep)) = smallest {
            selected.remove(&keep);
        }
    }
    Some(selected)
}

#[cfg(test)]
mod tests {
    use crate::UsenetEngine;
    use monarr_core::{
        config::{UsenetCompatConfig, UsenetConfig, UsenetQueueDriver::Nzbget},
        UsenetFileSelection::{Files, Group},
        UsenetQueueCommand as Cmd,
    };

    #[tokio::test]
    async fn parity_holds_preserve_payload_and_leave_one_index_or_smallest_volume() {
        let dir = tempfile::tempdir().unwrap();
        let db = monarr_db::Database::open_in_memory().unwrap();
        let cfg = UsenetConfig {
            download_dir: dir.path().into(),
            ..Default::default()
        };
        let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
        let scope = UsenetCompatConfig {
            enabled: true,
            writable: true,
            categories: vec!["tv".into()],
            ..Default::default()
        };
        let mut doc = String::from("<nzb>");
        for (i, (name, bytes)) in [
            ("movie.zip", 8192),
            ("movie.par2", 10913),
            ("[set] &quot;movie.vol000+001.par2&quot; yEnc (1/1)", 25000),
            ("movie.vol001+02.PAR2 yEnc (1/1)", 22000),
            ("fake.par2 yEncoding.mkv", 30000),
            ("film.vol1+3.par2", 40000),
            ("film.vol0+1.par2", 39000),
        ]
        .into_iter()
        .enumerate()
        {
            doc.push_str(&format!(r#"<file poster="p" subject="{name}"><groups><group>alt.test</group></groups><segments><segment number="1" bytes="{bytes}">{i}@test</segment></segments></file>"#));
        }
        doc.push_str("</nzb>");
        let command = |cmd| engine.queue_command(Nzbget, cmd, &scope);
        let append = Cmd::Append {
            bytes: doc.into_bytes(),
            category: "tv".into(),
            paused: false,
            marker: None,
            verified_handoff: false,
            duplicate: None,
        };
        assert_eq!(command(append).await.unwrap()["result"], 1);
        let pause = |selection, extra_only| Cmd::PausePars {
            selection,
            extra_only,
        };
        let files = || Cmd::Files {
            group: None,
            range: None,
        };
        let paused = |rows: serde_json::Value| {
            rows["result"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|v| v["Paused"] == true)
                .map(|v| v["ID"].as_i64().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            command(pause(Files([2, 3, 8].into()), false))
                .await
                .unwrap()["result"],
            false
        );
        assert!(paused(command(files()).await.unwrap()).is_empty());
        // Without an index in this subset keep the smallest volume (4).
        assert_eq!(
            command(pause(Files([3, 4, 6].into()), true)).await.unwrap()["result"],
            true
        );
        assert_eq!(paused(command(files()).await.unwrap()), [3, 6]);
        assert_eq!(
            command(pause(Group(1), true)).await.unwrap()["result"],
            true
        );
        assert_eq!(paused(command(files()).await.unwrap()), [3, 4, 6, 7]);
        assert_eq!(
            command(pause(Group(1), false)).await.unwrap()["result"],
            true
        );
        drop(engine);
        let engine = UsenetEngine::new_with_db(cfg, db);
        let view = engine.queue_command(Nzbget, files(), &scope).await.unwrap();
        assert_eq!(paused(view), [2, 3, 4, 6, 7]);
    }
}
