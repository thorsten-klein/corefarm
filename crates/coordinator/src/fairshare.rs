//! Fair share of a pool's helper slots between the initiators using it.
//!
//! Weighted max-min fairness ("water filling"): every initiator with work is
//! entitled to slots in proportion to its priority; one that wants less than
//! its entitlement gets what it wants, and the rest is shared among the others
//! the same way. Slots nobody claims right now are added to every limit, so an
//! initiator whose build is just starting can grow into idle capacity without
//! waiting for its next report.

/// One initiator's claim on a pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Claim {
    /// Priority, at least 1.
    pub weight: u32,
    /// Remote jobs it could run right now (running plus waiting).
    pub want: u32,
}

/// The remote job limit for each claim, in order. `cap` (the farm's
/// `max_remote_per_initiator`) bounds every result.
pub fn shares(total: u32, claims: &[Claim], cap: Option<u32>) -> Vec<u32> {
    let want: Vec<u32> = claims.iter().map(|c| cap.map_or(c.want, |m| c.want.min(m))).collect();
    let alloc = water_fill(total, claims, &want);
    let leftover = total.saturating_sub(alloc.iter().sum());
    alloc.iter().map(|a| cap.map_or(a + leftover, |m| (a + leftover).min(m))).collect()
}

fn water_fill(total: u32, claims: &[Claim], want: &[u32]) -> Vec<u32> {
    let mut alloc = vec![0u32; claims.len()];
    let mut open: Vec<usize> = (0..claims.len()).filter(|&i| want[i] > 0).collect();
    let mut remaining = total;
    while !open.is_empty() && remaining > 0 {
        let weights: u64 = open.iter().map(|&i| u64::from(claims[i].weight.max(1))).sum();
        let entitled = |i: usize| f64::from(remaining) * f64::from(claims[i].weight.max(1)) / weights as f64;
        let (satisfied, rest): (Vec<usize>, Vec<usize>) =
            open.iter().partition(|&&i| f64::from(want[i] - alloc[i]) <= entitled(i));
        if satisfied.is_empty() {
            split_proportionally(remaining, &rest, claims, &mut alloc);
            break;
        }
        for i in satisfied {
            remaining -= want[i] - alloc[i];
            alloc[i] = want[i];
        }
        open = rest;
    }
    alloc
}

/// Everyone in `open` wants more than its share: give each the integer part
/// of its share, and the slots left by rounding to the largest remainders.
fn split_proportionally(remaining: u32, open: &[usize], claims: &[Claim], alloc: &mut [u32]) {
    let weights: u64 = open.iter().map(|&i| u64::from(claims[i].weight.max(1))).sum();
    let mut parts: Vec<(usize, u32, u64)> = open
        .iter()
        .map(|&i| {
            let exact = u64::from(remaining) * u64::from(claims[i].weight.max(1));
            (i, (exact / weights) as u32, exact % weights)
        })
        .collect();
    let given: u32 = parts.iter().map(|p| p.1).sum();
    parts.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
    for (n, (i, whole, _)) in parts.into_iter().enumerate() {
        let extra = u32::from((n as u32) < remaining - given);
        alloc[i] += whole + extra;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(weight: u32, want: u32) -> Claim {
        Claim { weight, want }
    }

    #[test]
    fn equal_priorities_split_evenly() {
        assert_eq!(shares(10, &[c(1, 100), c(1, 100)], None), [5, 5]);
        assert_eq!(shares(9, &[c(1, 100), c(1, 100)], None), [5, 4]);
    }

    #[test]
    fn priorities_weight_the_split() {
        assert_eq!(shares(12, &[c(3, 100), c(1, 100)], None), [9, 3]);
    }

    #[test]
    fn unused_share_goes_to_the_others() {
        // The first wants 2 of its 5; the second gets the other 8.
        assert_eq!(shares(10, &[c(1, 2), c(1, 100)], None), [2, 8]);
        // Three-way: small claim satisfied, the rest split by weight.
        assert_eq!(shares(20, &[c(1, 2), c(1, 100), c(2, 100)], None), [2, 6, 12]);
    }

    #[test]
    fn idle_capacity_is_added_to_every_limit() {
        // Together they want 5 of 10: each may grow into the 5 idle slots.
        assert_eq!(shares(10, &[c(1, 3), c(1, 2)], None), [8, 7]);
        // An idle initiator may use whatever nobody claims.
        assert_eq!(shares(10, &[c(1, 0), c(1, 4)], None), [6, 10]);
    }

    #[test]
    fn cap_bounds_every_limit() {
        assert_eq!(shares(10, &[c(1, 100)], Some(4)), [4]);
        // The capped claim leaves its slots to the other.
        assert_eq!(shares(10, &[c(5, 100), c(1, 100)], Some(4)), [4, 4]);
        assert_eq!(shares(20, &[c(5, 100), c(1, 100)], Some(4)), [4, 4]);
    }

    #[test]
    fn edge_cases() {
        assert!(shares(10, &[], None).is_empty());
        assert_eq!(shares(0, &[c(1, 5), c(1, 5)], None), [0, 0]);
        // More initiators than slots: rounding never hands out more than there is.
        let s = shares(2, &[c(1, 9), c(1, 9), c(1, 9)], None);
        assert_eq!(s.iter().sum::<u32>(), 2);
        // Weight 0 is treated as 1.
        assert_eq!(shares(4, &[c(0, 9), c(1, 9)], None), [2, 2]);
    }
}
