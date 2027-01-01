use super::division::allocate;
use super::INSUFFICIENT;

#[test]
fn one_member_splitting_a_pack_does_not_buy_more_rounding_turns() {
    for pool in 1..=76 {
        for cursor in 0..6 {
            let flat = allocate(&["a", "b"], &[38, 38], pool, cursor, |_| Ok(())).unwrap();
            let split = allocate(
                &["a", "a", "a", "b"],
                &[10, 9, 19, 38],
                pool,
                cursor,
                |_| Ok(()),
            )
            .unwrap();
            assert_eq!(flat[0], split[..3].iter().sum::<i64>());
            assert_eq!(flat[1], split[3]);
            assert_eq!(
                flat[0],
                pool / 2 + i64::from(cursor % 2 == 0 && pool % 2 != 0)
            );
        }
    }
}

#[test]
fn daily_or_prefix_limit_releases_the_rest_for_eligible_members() {
    let allocation = allocate(&["a", "b", "c"], &[38; 3], 45, 0, |amounts| {
        if amounts[0] + amounts[1] > 9 || amounts[0] > 3 {
            Err(INSUFFICIENT)
        } else {
            Ok(())
        }
    })
    .unwrap();
    assert_eq!(allocation, [3, 6, 36]);
    let failure = allocate(&["a", "b"], &[38, 38], 0, 0, |_| Err("reward_overlap"));
    assert_eq!(failure, Err("reward_overlap"));
}

#[test]
fn constrained_splits_never_exceed_demand_or_leave_a_feasible_unit_idle() {
    let mut seed = 47_u64;
    let mut draw = |max: i64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((seed >> 24) % (max as u64)) as i64
    };
    let members = ["a", "a", "a", "b", "b", "c", "d", "e", "f"];
    for cursor in 0..512 {
        let demands = members.map(|_| draw(150) + 1);
        let total = draw(800);
        let day = draw(540);
        let prefix = draw(235);
        let member = draw(80);
        let valid = |v: &[i64]| {
            v.iter().sum::<i64>() <= total
                && v[2..].iter().sum::<i64>() <= day
                && v[..5].iter().sum::<i64>() <= prefix
                && v[..3].iter().sum::<i64>() <= member
        };
        let mut allocation = allocate(&members, &demands, total, cursor, |v| {
            if valid(v) {
                Ok(())
            } else {
                Err(INSUFFICIENT)
            }
        })
        .unwrap();
        assert!(valid(&allocation));
        for (i, n) in demands.into_iter().enumerate() {
            assert!((0..=n).contains(&allocation[i]));
            if allocation[i] < n {
                allocation[i] += 1;
                assert!(!valid(&allocation));
                allocation[i] -= 1;
            }
        }
    }
}
