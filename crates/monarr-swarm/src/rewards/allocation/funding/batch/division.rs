//! Weight by unpaid exposure, then distribute indivisible milli-BP by
//! largest remainder. Group by member before choosing episodes. Only a
//! committed round advances the cursor within each set of exact ties.
use super::*;

fn split(weights: &[i64], pool: i64, rotate: usize, round_up: bool) -> Vec<i64> {
    let total = weights.iter().sum::<i64>();
    if total == 0 {
        return vec![0; weights.len()];
    }
    // A valid quote is bounded to seven days at the maximum rescue rate.
    // Use wide products even across all slots.
    let product = |i: usize| i128::from(weights[i]) * i128::from(pool);
    let mut amounts: Vec<_> = (0..weights.len())
        .map(|i| (product(i) / i128::from(total)) as i64)
        .collect();
    if round_up {
        let extra = pool - amounts.iter().sum::<i64>();
        let mut ranks = BTreeMap::<_, Vec<_>>::new();
        for i in 0..weights.len() {
            ranks
                .entry(product(i) % i128::from(total))
                .or_default()
                .push(i);
        }
        for tie in ranks.values_mut() {
            let shift = rotate % tie.len();
            tie.rotate_left(shift);
        }
        for i in ranks.into_values().rev().flatten().take(extra as usize) {
            amounts[i] += 1;
        }
    }
    amounts
}

fn propose(members: &[&str], needs: &[i64], pool: i64, rotate: usize, round_up: bool) -> Vec<i64> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for (i, member) in members.iter().enumerate() {
        if needs[i] > 0 {
            groups.entry(member).or_default().push(i);
        }
    }
    let weights: Vec<i64> = groups
        .values()
        .map(|indices| indices.iter().map(|&i| needs[i]).sum())
        .collect();
    let mut out = vec![0; needs.len()];
    for (indices, share) in groups.values().zip(split(&weights, pool, rotate, round_up)) {
        let files: Vec<i64> = indices.iter().map(|&i| needs[i]).collect();
        for (&i, value) in indices.iter().zip(split(&files, share, rotate, round_up)) {
            out[i] = value;
        }
    }
    out
}

fn fits(test: &mut impl FnMut(&[i64]) -> Result<()>, shares: &[i64]) -> Result<bool> {
    match test(shares) {
        Ok(()) => Ok(true),
        Err(INSUFFICIENT) => Ok(false),
        Err(e) => Err(e),
    }
}

pub(in crate::rewards::allocation::funding) fn divide(
    offers: &[Offer],
    demands: &[i64],
    budget: i64,
    round: u64,
    check: impl FnMut(&[i64]) -> Result<()>,
) -> Result<Vec<i64>> {
    let members: Vec<_> = offers
        .iter()
        .map(|o| o.quote.grant.member_id.as_str())
        .collect();
    allocate(&members, demands, budget, (round - 1) as usize, check)
}

pub(super) fn allocate(
    members: &[&str],
    demands: &[i64],
    budget: i64,
    rotate: usize,
    mut check: impl FnMut(&[i64]) -> Result<()>,
) -> Result<Vec<i64>> {
    let mut shares = vec![0; demands.len()];
    let mut active = vec![true; demands.len()];
    check(&shares)?; // Includes structural conflicts in otherwise omitted slots.
    for _ in 0..demands.len() {
        let needs: Vec<_> = demands
            .iter()
            .enumerate()
            .map(|(i, n)| if active[i] { n - shares[i] } else { 0 })
            .collect();
        let pool = needs
            .iter()
            .sum::<i64>()
            .min(budget - shares.iter().sum::<i64>());
        if pool == 0 {
            break;
        }
        let proposal = |pool, round_up| {
            let mut attempt = propose(members, &needs, pool, rotate, round_up);
            for (value, prior) in attempt.iter_mut().zip(&shares) {
                *value += prior;
            }
            attempt
        };
        let all = proposal(pool, true);
        if fits(&mut check, &all)? {
            return Ok(all);
        }

        // A member, prefix, date or edition binds before the whole fund.
        // Largest-remainder rounding is not monotone. Binary search only the
        // nested floors, which are monotone lower bounds on each share.
        let (mut low, mut high) = (0, pool + 1);
        while high - low > 1 {
            let mid = low + (high - low) / 2;
            if fits(&mut check, &proposal(mid, false))? {
                low = mid;
            } else {
                high = mid;
            }
        }
        let floor = proposal(low, false);
        let minimum = floor.iter().sum::<i64>() - shares.iter().sum::<i64>();
        let mut chosen = None;
        // At most one fractional unit per file and one per member were
        // discarded. Check the nearby exact distributions from largest down.
        for amount in (minimum..=low).rev() {
            let trial = proposal(amount, true);
            if fits(&mut check, &trial)? {
                chosen = Some(trial);
                break;
            }
        }
        let mut candidate = chosen.unwrap_or_else(|| floor.clone());
        let mut frozen = blocked(&mut check, &candidate, demands, &active)?;
        if frozen.is_empty() {
            // Rounding may have shifted the bound to a different file.
            // Start from the monotone point and take one more unit per
            // eligible slot in rotating order until a hard limit is reached.
            candidate = floor;
            for offset in 0..demands.len() {
                let i = (rotate + offset) % demands.len();
                if !active[i] || candidate[i] == demands[i] {
                    continue;
                }
                candidate[i] += 1;
                if !fits(&mut check, &candidate)? {
                    candidate[i] -= 1;
                    frozen.push(i);
                }
            }
        }
        if frozen.is_empty() {
            return Err(INSUFFICIENT);
        }
        for i in frozen {
            active[i] = false;
        }
        shares = candidate;
    }
    check(&shares)?;
    Ok(shares)
}

fn blocked(
    check: &mut impl FnMut(&[i64]) -> Result<()>,
    candidate: &[i64],
    demands: &[i64],
    active: &[bool],
) -> Result<Vec<usize>> {
    let mut frozen = Vec::new();
    let mut probe = candidate.to_vec();
    for (i, &amount) in candidate.iter().enumerate() {
        if !active[i] || amount == demands[i] {
            continue;
        }
        probe[i] += 1;
        if !fits(check, &probe)? {
            frozen.push(i);
        }
        probe[i] -= 1;
    }
    Ok(frozen)
}
