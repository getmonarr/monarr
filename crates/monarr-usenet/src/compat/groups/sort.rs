//! Stable SAB group ordering. Only slots within a priority class can trade
//! owners. Equal keys keep the order established by the latest manual edit.
use super::{BTreeMap, JobRecord, UsenetQueueIdentity, UsenetSabSort};
use std::cmp::Ordering;

pub(super) fn permutation(
    owners: &[UsenetQueueIdentity],
    jobs: &BTreeMap<String, JobRecord>,
    field: UsenetSabSort,
    descending: bool,
) -> Vec<usize> {
    let mut slots: Vec<_> = (0..owners.len()).collect();
    let record = |i: usize| &jobs[&owners[i].info_hash];
    let priorities: Vec<_> = slots.iter().map(|&i| record(i).schedule.priority).collect();
    // Project each job once. Reading all files in the comparator would
    // multiply work under the queue lock for large multi-volume jobs.
    let mut sort = |compare: &dyn Fn(usize, usize) -> Ordering| {
        slots.sort_by(|&a, &b| {
            priorities[b].cmp(&priorities[a]).then_with(|| {
                let order = compare(a, b);
                if descending {
                    order.reverse()
                } else {
                    order
                }
            })
        });
    };
    match field {
        // The public name is a constant prefix plus a lowercase opaque marker.
        UsenetSabSort::Name => sort(&|a, b| owners[a].marker.cmp(&owners[b].marker)),
        UsenetSabSort::AverageAge => {
            let dates: Vec<_> = owners
                .iter()
                .map(|q| {
                    let rec = &jobs[&q.info_hash];
                    let fallback = rec.info.added_at.timestamp();
                    let files = &rec.doc.files;
                    let sum: i128 = files
                        .iter()
                        .map(|file| i128::from(file.posted_at.unwrap_or(fallback)))
                        .sum();
                    (sum, files.len() as i128)
                })
                .collect();
            // Smaller age means a later average posting date. Cross multiply
            // to retain sub-second differences across different file counts.
            sort(&|a, b| (dates[b].0 * dates[a].1).cmp(&(dates[a].0 * dates[b].1)));
        }
        UsenetSabSort::Size | UsenetSabSort::RemainingBytes | UsenetSabSort::RemainingFraction => {
            let sizes: Vec<_> = owners
                .iter()
                .map(|q| {
                    let (total, left, _) = super::super::live_sizes(&jobs[&q.info_hash], false);
                    (total, left)
                })
                .collect();
            sort(&|a, b| match field {
                UsenetSabSort::Size => sizes[a].0.cmp(&sizes[b].0),
                UsenetSabSort::RemainingBytes => sizes[a].1.cmp(&sizes[b].1),
                _ => fraction(sizes[a], sizes[b]),
            });
        }
    }
    slots
}

fn fraction((total_a, left_a): (u64, u64), (total_b, left_b): (u64, u64)) -> Ordering {
    let ratio = |total, left| if total == 0 { (1, 1) } else { (left, total) };
    let (a, b) = ratio(total_a, left_a);
    let (c, d) = ratio(total_b, left_b);
    (u128::from(a) * u128::from(d)).cmp(&(u128::from(c) * u128::from(b)))
}

#[test]
fn usenet_group_order_sab_remaining_fraction_retains_precision() {
    let max = u64::MAX;
    assert_eq!(fraction((0, 0), (23, 23)), Ordering::Equal);
    assert_eq!(
        fraction((max, max - 1), (max - 1, max - 2)),
        Ordering::Greater
    );
    assert_eq!(fraction((20, 5), (8, 4)), Ordering::Less);
}
