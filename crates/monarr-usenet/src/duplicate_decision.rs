//! Pure duplicate arbitration for a single authorized queue partition.
//!
//! Supply the complete queue and history in stable order under the writer
//! lock. Only untouched jobs may be parked. Treat started or leased work as
//! Processing. The caller must atomically persist all changes before dispatch.
//! No branch deletes files, cancels an active processor or grants a fresh ID.

use monarr_core::UsenetDuplicateMode as Mode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Queued,
    Processing,
    Success,
    Good,
    Failed,
    /// Healthy backup with enough retained data and authorization to resume.
    Backup,
    /// Bad, deleted, unhealthy or otherwise unavailable for promotion.
    Ineligible,
}

#[derive(Debug, Clone, Copy)]
pub struct Entry<'a> {
    /// Stable NZB content identity. Replay protection applies in every mode.
    pub id: &'a str,
    pub name: &'a str,
    pub key: &'a str,
    pub score: i32,
    pub mode: Mode,
    pub state: State,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision<'a> {
    Accept { park: Vec<&'a str> },
    Backup,
    Skip,
    Replay,
}

impl Entry<'_> {
    pub(super) fn same_release(&self, other: &Entry<'_>) -> bool {
        if self.key.is_empty() || other.key.is_empty() {
            !self.name.is_empty() && self.name.eq_ignore_ascii_case(other.name)
        } else {
            self.key.eq_ignore_ascii_case(other.key)
        }
    }
}

/// Higher scores win. A good mark is stronger than a score. Collect every
/// proposed demotion before returning so that a later blocker cancels them all.
pub fn decide<'a>(incoming: &Entry<'_>, existing: &[Entry<'a>]) -> Decision<'a> {
    if existing.iter().any(|job| job.id == incoming.id) {
        return Decision::Replay;
    }
    if incoming.id.is_empty() || (incoming.key.is_empty() && incoming.name.is_empty()) {
        return Decision::Skip;
    }
    let mut park = Vec::new();
    if incoming.mode == Mode::Force {
        return Decision::Accept { park };
    }
    let mut blocked = false;
    for job in existing
        .iter()
        .filter(|j| j.mode != Mode::Force && incoming.same_release(j))
    {
        if job.state == State::Good {
            return Decision::Skip;
        }
        // ALL bypasses the score only when it arrives. A later SCORE
        // submission still compares against it. FORCE is excluded both ways.
        if incoming.mode == Mode::All {
            continue;
        }
        match job.state {
            State::Success if job.score >= incoming.score => blocked = true,
            State::Queued | State::Processing if job.score >= incoming.score => blocked = true,
            State::Queued => park.push(job.id),
            _ => {}
        }
    }
    if blocked {
        Decision::Backup
    } else {
        Decision::Accept { park }
    }
}

/// Select at most one eligible alternative, preserving the first tie. Recheck
/// against both identities because name fallback is not transitive when an
/// entry lacks a key. A promotion never displaces unrelated queued work.
pub fn promote<'a>(failed: &Entry<'_>, existing: &[Entry<'a>]) -> Option<&'a str> {
    if failed.mode != Mode::Score || failed.state != State::Failed || failed.id.is_empty() {
        return None;
    }
    let mut best: Option<&Entry<'a>> = None;
    for job in existing {
        if job.state != State::Backup
            || job.mode == Mode::Force
            || job.id.is_empty()
            || job.id == failed.id
            || !job.same_release(failed)
            || best.is_some_and(|b| b.score >= job.score)
        {
            continue;
        }
        best = Some(job);
    }
    let best = best?;
    for row in existing {
        if row.id == best.id && !std::ptr::eq(row, best) {
            return None;
        }
        if row.mode == Mode::Force || !(row.same_release(failed) || row.same_release(best)) {
            continue;
        }
        match row.state {
            State::Good => return None,
            State::Queued | State::Processing | State::Success if row.score >= best.score => {
                return None
            }
            _ => {}
        }
    }
    Some(best.id)
}

/// Normalize a release title into a deterministic ASCII lowercase key for RSS/feed
/// duplicate matching when no explicit `DupeKey` is supplied.
pub fn canonical_release_key(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut last_sep = true;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_sep = false;
        } else if !last_sep {
            out.push(' ');
            last_sep = true;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Apply duplicate arbitration for an RSS-accepted candidate while using a canonicalized
/// title fallback when neither side carries an explicit `DupeKey`.
///
/// Standalone RSS arbitration helper kept public for upcoming control-plane wiring.
pub fn decide_rss_candidate<'a>(incoming: &Entry<'_>, existing: &[Entry<'a>]) -> Decision<'a> {
    if !incoming.key.is_empty() {
        return decide(incoming, existing);
    }
    let inc_norm = canonical_release_key(incoming.name);
    if inc_norm.is_empty() {
        return Decision::Skip;
    }
    let normalized_existing: Vec<String> = existing
        .iter()
        .map(|row| {
            if row.key.is_empty() {
                canonical_release_key(row.name)
            } else {
                String::new()
            }
        })
        .collect();
    let adjusted_existing: Vec<Entry<'_>> = existing
        .iter()
        .zip(&normalized_existing)
        .map(|(row, norm)| {
            if row.key.is_empty() {
                Entry {
                    key: norm.as_str(),
                    ..*row
                }
            } else {
                *row
            }
        })
        .collect();
    let adjusted_incoming = Entry {
        key: inc_norm.as_str(),
        ..*incoming
    };
    match decide(&adjusted_incoming, &adjusted_existing) {
        Decision::Accept { park } => Decision::Accept {
            park: park
                .into_iter()
                .filter_map(|pid| existing.iter().find(|e| e.id == pid).map(|e| e.id))
                .collect(),
        },
        Decision::Backup => Decision::Backup,
        Decision::Skip => Decision::Skip,
        Decision::Replay => Decision::Replay,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(id: &'static str, score: i32, state: State) -> Entry<'static> {
        Entry {
            id,
            name: "Episode",
            key: "series=42-S01E02",
            score,
            mode: Mode::Score,
            state,
        }
    }

    #[test]
    fn duplicate_key_overrides_name_and_forced_replay_is_still_idempotent() {
        let old = row("old", 2, State::Good);
        let mut new = row("new", 3, State::Queued);
        new.key = "series=42-S01E03";
        assert_eq!(decide(&new, &[old]), Decision::Accept { park: vec![] });
        new.key = "";
        assert_eq!(decide(&new, &[old]), Decision::Skip);
        new.name = "different";
        new.key = "SERIES=42-s01e02";
        new.mode = Mode::All;
        assert_eq!(decide(&new, &[old]), Decision::Skip);
        assert_eq!(
            decide(&new, &[row("other", 4, State::Success)]),
            Decision::Accept { park: vec![] }
        );
        new.mode = Mode::Force;
        assert_eq!(decide(&new, &[old]), Decision::Accept { park: vec![] });
        new.id = old.id;
        assert_eq!(decide(&new, &[old]), Decision::Replay);
    }

    #[test]
    fn duplicate_score_never_partially_parks_or_preempts_processing() {
        let low = row("low", i32::MIN, State::Queued);
        let busy = row("busy", -7, State::Processing);
        let new = row("new", -1, State::Queued);
        let tie = row("tie", -1, State::Queued);
        assert_eq!(
            decide(&new, &[low, busy]),
            Decision::Accept { park: vec!["low"] }
        );
        assert_eq!(decide(&new, &[low, tie]), Decision::Backup);
        assert_eq!(decide(&new, &[tie, low]), Decision::Backup);
        assert_eq!(
            decide(&new, &[tie, low, row("done", 0, State::Success)]),
            Decision::Backup
        );
        assert_eq!(
            decide(&new, &[tie, low, row("manual", i32::MIN, State::Good)]),
            Decision::Skip
        );
        assert_eq!(
            decide(
                &new,
                &[Entry {
                    mode: Mode::Force,
                    ..tie
                }]
            ),
            Decision::Accept { park: vec![] }
        );
    }

    #[test]
    fn duplicate_all_matches_nzbget_when_a_scored_upload_arrives_later() {
        let all = Entry {
            mode: Mode::All,
            ..row("all", 30, State::Queued)
        };
        let low = row("lower", 5, State::Queued);
        let high = row("winner", 90, State::Queued);
        assert_eq!(decide(&all, &[high]), Decision::Accept { park: vec![] });
        assert_eq!(decide(&low, &[all]), Decision::Backup);
        assert_eq!(
            decide(&high, &[all]),
            Decision::Accept { park: vec!["all"] }
        );
        let backup = Entry {
            state: State::Backup,
            ..all
        };
        assert_eq!(
            promote(
                &Entry {
                    state: State::Failed,
                    ..high
                },
                &[backup]
            ),
            Some("all")
        );
        assert_eq!(
            promote(
                &Entry {
                    state: State::Failed,
                    ..all
                },
                &[Entry {
                    state: State::Backup,
                    ..low
                }]
            ),
            None
        );
    }

    #[test]
    fn duplicate_promotion_requires_failure_and_healthy_best_with_no_better_owner() {
        let failed = row("winner", 99, State::Failed);
        let mut rows = [
            row("broken", 77, State::Ineligible),
            row("a", 1, State::Backup),
            row("b", 2, State::Backup),
            row("c", 2, State::Backup),
            failed,
        ];
        assert_eq!(promote(&failed, &rows), Some("b"));
        assert_eq!(
            promote(
                &Entry {
                    state: State::Processing,
                    ..failed
                },
                &rows
            ),
            None
        );
        assert_eq!(
            promote(
                &Entry {
                    mode: Mode::All,
                    ..failed
                },
                &rows
            ),
            None
        );
        for state in [
            State::Queued,
            State::Processing,
            State::Success,
            State::Good,
        ] {
            rows[0] = row("blocker", 2, state);
            assert_eq!(promote(&failed, &rows), None);
        }
        rows[0].score = -1;
        assert_eq!(promote(&failed, &rows), None);
        rows[0].state = State::Success;
        assert_eq!(promote(&failed, &rows), Some("b"));
        rows[2].state = State::Queued;
        assert_eq!(promote(&failed, &rows), None);
    }

    #[test]
    fn duplicate_promotion_does_not_bridge_unrelated_explicit_keys() {
        let failed = row("lost", 8, State::Failed);
        let backup = Entry {
            key: "",
            ..row("fallback", 1, State::Backup)
        };
        let other = Entry {
            key: "different",
            ..row("other", 2, State::Queued)
        };
        assert_eq!(promote(&failed, &[other, backup]), None);
        assert_eq!(promote(&failed, &[other]), None);
        assert_eq!(promote(&failed, &[backup, backup]), None);
    }

    #[test]
    fn rss_duplicate_candidate_normalizes_separators_without_overriding_explicit_keys() {
        assert_eq!(
            canonical_release_key("Night.Ferry_S01E02 - 1080p!"),
            "night ferry s01e02 1080p"
        );
        let existing = [Entry {
            id: "old",
            name: "Night.Ferry.S01E02.1080p",
            key: "",
            score: 50,
            mode: Mode::Score,
            state: State::Success,
        }];
        let lower_variant = Entry {
            id: "new-1",
            name: "Night_Ferry S01E02-1080p",
            key: "",
            score: 40,
            mode: Mode::Score,
            state: State::Queued,
        };
        assert_eq!(
            decide_rss_candidate(&lower_variant, &existing),
            Decision::Backup
        );

        let higher_explicit = Entry {
            id: "new-2",
            name: "Night_Ferry S01E02-1080p",
            key: "tvdb=999-S01E02",
            score: 40,
            mode: Mode::Score,
            state: State::Queued,
        };
        assert_eq!(
            decide_rss_candidate(&higher_explicit, &existing),
            Decision::Accept { park: vec![] }
        );
    }
}
