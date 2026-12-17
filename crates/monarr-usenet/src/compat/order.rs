//! Schedule files without changing the manifest indices used for recovery.
use super::{super::JobRecord, Result, UsenetQueueIdentity};
use monarr_core::UsenetFileMove;
use monarr_db::Database;

pub(super) async fn apply(
    db: &Database,
    owner: &UsenetQueueIdentity,
    rec: &mut JobRecord,
    ids: &[i32],
    movement: UsenetFileMove,
) -> Result<bool> {
    if ids.is_empty() || ids.len() > 256 {
        return Ok(false);
    }
    let mut requested = Vec::with_capacity(ids.len());
    let mut selected = vec![false; owner.file_count];
    for &id in ids {
        let Ok(index) = usize::try_from(i64::from(id) - owner.first_file_id) else {
            return Ok(false);
        };
        if index >= selected.len()
            || rec.file_states[index].finalized
            || std::mem::replace(&mut selected[index], true)
        {
            return Ok(false);
        }
        requested.push(index);
    }

    // Completed files have already left the scheduling queue. Freeze their
    // slots and count offsets only among unfinished inputs.
    let mut order = rec.file_order.to_vec();
    let active = |&i: &usize| !rec.file_states[i].finalized;
    let pending: Vec<_> = order.iter().copied().filter(active).collect();
    let moved = shifted(&pending, &selected, &requested, movement);
    for (slot, idx) in order.iter_mut().filter(|i| active(i)).zip(moved) {
        *slot = idx;
    }
    if order != rec.file_order {
        // The owner lock is held. Failed writes leave the visible order and
        // all in-flight workers untouched.
        db.save_usenet_file_order(owner, &order).await?;
        rec.file_order = order;
        rec.schedule_revision = rec.schedule_revision.wrapping_add(1);
    }
    Ok(true)
}

// A move changes how many unselected rows precede each selected row.
// Both subsequences stay stable. Merge once, even for very large offsets.
pub(super) fn shifted(
    pending: &[usize],
    selected: &[bool],
    requested: &[usize],
    movement: UsenetFileMove,
) -> Vec<usize> {
    let mut untouched = pending.iter().copied().filter(|&i| !selected[i]);
    let mut output = Vec::with_capacity(pending.len());
    if movement == UsenetFileMove::Reorder {
        output.extend_from_slice(requested);
    } else {
        let mut before = 0usize;
        let mut emitted = 0usize;
        for &idx in pending {
            if !selected[idx] {
                before += 1;
                continue;
            }
            let target = match movement {
                UsenetFileMove::Top => 0,
                UsenetFileMove::Bottom => pending.len(),
                UsenetFileMove::Offset(delta) => before.saturating_add_signed(delta as isize),
                UsenetFileMove::Reorder => unreachable!(),
            };
            output.extend(untouched.by_ref().take(target - emitted));
            emitted = target;
            output.push(idx);
        }
    }
    output.extend(untouched);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use UsenetFileMove::*;

    #[test]
    fn moves_preserve_relative_order_and_clip_offsets_like_nzbget() {
        // Seven-file response sequences from the NZBGet 26.3 loopback fixture.
        let pending = [1, 2, 3, 4, 5, 6, 7];
        for (movement, ids, expected) in [
            (Top, vec![5, 2], [2, 5, 1, 3, 4, 6, 7]),
            (Reorder, vec![5, 2], [5, 2, 1, 3, 4, 6, 7]),
            (Bottom, vec![7, 6, 3], [1, 2, 4, 5, 3, 6, 7]),
            (Offset(2), vec![5, 2], [1, 3, 4, 2, 6, 7, 5]),
            (Offset(-2), vec![7, 6, 3], [3, 1, 2, 6, 7, 4, 5]),
            (Offset(1), vec![2, 3, 4], [1, 5, 2, 3, 4, 6, 7]),
            (Offset(i32::MAX), vec![2, 5], [1, 3, 4, 6, 7, 2, 5]),
            (Offset(i32::MIN), vec![2, 5], [2, 5, 1, 3, 4, 6, 7]),
        ] {
            let mut selected = [false; 8];
            for &id in &ids {
                selected[id] = true;
            }
            assert_eq!(shifted(&pending, &selected, &ids, movement), expected);
        }
    }
}
