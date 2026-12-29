//! Offline counterfactuals for docs/design/mycelium-incentives.md.
//! Inputs are illustrative. No account data, daemon, or network is involved.
use monarr_swarm_econ::{
    ledger::{FLAG_BOND_MBP, VOUCHER_BURN_MBP},
    mint::{
        apply_daily_mint_caps, compute_hourly_base_mbp, hnr_terms, CompletionRecord, MintInput, GIB,
    },
    requests::{
        select_arbitrators_excluding_disputer, ArbitratorCandidate, MIN_REQUEST_MBP,
        REQUEST_POS_PASS_RATE_MIN,
    },
    tree_risk::invite_quota,
    MemberId, Rank, SubnetPrefix, MAX_TREE_DEPTH, MBP_PER_BP, SECS_PER_DAY,
};
use std::collections::BTreeMap;

fn network(id: u8) -> SubnetPrefix {
    SubnetPrefix::v4(10, 0, id)
}

fn hourly(gib: u64, networks: u8, completions: u8, age_days: u32) -> i64 {
    compute_hourly_base_mbp(&MintInput {
        infohash: "synthetic".into(),
        size_bytes: gib * GIB,
        is_audio_or_ebook: false,
        seeder_subnets: (0..networks).map(network).collect(),
        completions: (0..completions)
            .map(|i| CompletionRecord {
                subtree_anchor: MemberId::new(format!("tree-{i}")),
                subnet: network(i + 100),
            })
            .collect(),
        fulfilled_verified_request: false,
        seed_age_days: f64::from(age_days),
        is_swarm_original: false,
        is_active_rescue_30d: false,
        prior_seeder_30d: false,
    })
}

fn bp(mbp: i64) -> f64 {
    mbp as f64 / MBP_PER_BP as f64
}

// Each threshold is a separate first-passage question, with no preceding spend.
fn affordability() {
    let prices = [
        FLAG_BOND_MBP,
        MIN_REQUEST_MBP,
        hnr_terms(10 * GIB).buffer_pass_price_mbp,
        VOUCHER_BURN_MBP,
    ];
    println!("10 GiB each | copies held, networks per release, completions, verified hours/day");
    println!("=> BP on days 21, 30, 90, 365 | first days to flag, request, buffer, voucher cost");
    for (count, n, c, hours) in [
        (1, 1, 0, 24),
        (1, 1, 0, 8),
        (1, 2, 1, 24),
        (1, 2, 2, 24),
        (5, 2, 2, 24),
        (10, 2, 2, 24),
    ] {
        let mut balance = 0;
        let mut snapshots = Vec::new();
        let mut days = [None; 4];
        for day in 1..=365 {
            // These small portfolios never reach the taper or daily caps.
            balance += count * hours * hourly(10, n, c, day - 1);
            for (hit, price) in days.iter_mut().zip(prices) {
                if balance >= price {
                    hit.get_or_insert(day);
                }
            }
            if matches!(day, 21 | 30 | 90 | 365) {
                snapshots.push(bp(balance));
            }
        }
        println!("{count}, {n}, {c}, {hours} => {snapshots:?} | {days:?}");
    }
}

// One spare slot. A second network for A vs a sixth for B.
// The probability of a useful addition is the probability that every existing
// copy is unavailable while the new one can serve. Assume independence here.
fn allocation() {
    for c in 0..=2 {
        println!(
            "A with {c} completion(s) vs B with 2, BP/hour: {:.3} vs {:.3}",
            bp(hourly(10, 2, c, 0)),
            bp(hourly(10, 6, 2, 0))
        );
    }
    for p in [0.5_f64, 0.8, 0.95] {
        let gain_a = p * (1.0 - p);
        let gain_b = p * (1.0 - p).powi(5);
        println!(
            "Reach {p:.0}% | extra successes per 100 A attempts and 10,000 B attempts: \
            {:.4} vs {:.4} | B/A demand at parity: {:.2}x",
            100.0 * gain_a,
            10_000.0 * gain_b,
            gain_a / gain_b,
            p = p * 100.0
        );
    }
}

// Exact binomial probabilities conditional on independent samples and constant
// pass probability. This is a measurement sensitivity check, not an uptime model.
fn hold_acceptance(n: u32, pass: f64) -> f64 {
    let min_passed = (REQUEST_POS_PASS_RATE_MIN * f64::from(n)).ceil() as u32;
    let mut mass = pass.powf(f64::from(n));
    let mut sum = mass;
    for failed in 1..=n - min_passed {
        mass *= f64::from(n - failed + 1) / f64::from(failed) * (1.0 - pass) / pass;
        sum += mass;
    }
    sum
}

fn panels() {
    for n in 4..=6 {
        let pool: Vec<_> = (0..n)
            .map(|i| ArbitratorCandidate {
                member_id: MemberId::new(format!("member-{i}")),
                rank: Rank::Sentinel,
                is_supernode: true,
                subtree_anchor: MemberId::new(format!("tree-{i}")),
                subnet: network(i),
            })
            .collect();
        let possible = |third_party| {
            select_arbitrators_excluding_disputer(
                "review",
                &pool[0].subtree_anchor,
                &pool[0].subnet,
                &pool[1].subtree_anchor,
                &pool[1].subnet,
                third_party,
                &pool,
            )
            .is_ok()
        };
        println!(
            "{n} groups | panel possible with two / three groups excluded: {} / {}",
            possible(None),
            possible(Some(&pool[2].member_id))
        );
    }
}

// Illustrate one possible application of the quota schedule. Each invite is
// immediately taken up by a hosted user. No attrition, bonuses or reserved seats.
fn recruitment() {
    let root = invite_quota(0, true, Rank::Initiate, 0);
    let first = 45;
    let member = invite_quota(1, false, Rank::Archivist, first * SECS_PER_DAY);
    let roots = 5;
    for cadence in [member.drip_cadence_days.unwrap(), 45, 30] {
        let mut cohort = [0_u32; 181];
        cohort[0] = roots * root.start_slots;
        let step = root.drip_cadence_days.unwrap() as usize;
        for day in (step..cohort.len()).step_by(step) {
            cohort[day] = roots;
        }
        let mut by_depth = Vec::new();
        for _ in 1..=MAX_TREE_DEPTH {
            by_depth.push(cohort.iter().sum::<u32>());
            let mut next = [0; 181];
            for (day, people) in cohort.iter().enumerate() {
                let ready = day + first as usize;
                if ready < next.len() {
                    next[ready] += people * member.start_slots;
                    let step = cadence as usize;
                    for d in (ready + step..next.len()).step_by(step) {
                        next[d] += people;
                    }
                }
            }
            cohort = next;
        }
        println!("After 180 days at {cadence}d member cadence | recruits by depth {by_depth:?}, total {}",
            by_depth.iter().sum::<u32>());
    }
}

fn main() {
    affordability();
    for n in [1, 2, 3, 5, 6, 100] {
        let each = bp(hourly(10, n, 2, 0));
        println!(
            "{n} networks | BP/h each and in total: {each:.3} / {:.3}",
            each * f64::from(n)
        );
    }
    for size in [10, 40] {
        let pack = bp(hourly(size, 1, 0, 0));
        let singles = 10.0 * bp(hourly(size / 10, 1, 0, 0));
        println!(
            "{size} GiB | pack {pack:.3}, ten episodes {singles:.3}, {:.2}x",
            singles / pack
        );
    }
    let members: BTreeMap<_, _> = (0..5)
        .map(|i| (MemberId::new(format!("member-{i}")), network(0)))
        .collect();
    let claims = members
        .keys()
        .map(|m| (m.clone(), vec![6_000 * MBP_PER_BP]))
        .collect();
    let (awards, _) = apply_daily_mint_caps(&members, &claims);
    println!(
        "Five equal claims on one subnet in ID order, BP: {:?}",
        awards.values().map(|&v| bp(v)).collect::<Vec<_>>()
    );
    allocation();
    for n in [1, 10, 19, 20, 40, 60, 100] {
        println!(
            "{n} samples | clearance at 90%, 95%, 98%, 99%: {:.1?}%",
            [0.90, 0.95, 0.98, 0.99].map(|p| 100.0 * hold_acceptance(n, p))
        );
    }
    panels();
    recruitment();
}
