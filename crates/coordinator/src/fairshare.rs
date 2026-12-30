//! Fair share of the helper slots between the initiators using them.
//!
//! Weighted max-min fairness: every initiator with work is entitled to slots
//! in proportion to its priority; one that wants less than its share gets what
//! it wants, and the rest is shared among the others the same way. Slots
//! nobody claims right now are added to every limit, so an initiator whose
//! build is just starting can grow into idle capacity without waiting for its
//! next report.
//!
//! Initiators and helpers can be in several pools, so each initiator may
//! reach other helpers. Helpers that the same initiators reach are one group.

use std::cmp::Ordering;
use std::collections::VecDeque;

/// What one initiator wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Claim {
    /// Priority, at least 1.
    pub weight: u32,
    /// Remote jobs it could run right now (running plus waiting).
    pub want: u32,
}

/// Slots that the same claims can use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub slots: u32,
    /// Indexes of the claims.
    pub users: Vec<usize>,
}

/// The result for one claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Share {
    /// Its slots, at most what it wants.
    pub slots: u32,
    /// Its limit: its slots and those nobody claims.
    pub limit: u32,
}

/// The share of each claim, in order.
pub fn shares(groups: &[Group], claims: &[Claim]) -> Vec<Share> {
    let mut table = Table::new(groups, claims.len());
    let mut got = vec![0u32; claims.len()];
    let mut open: Vec<usize> = (0..claims.len()).filter(|&i| claims[i].want > 0).collect();
    // One slot at a time, to the claim that has the least for its weight.
    while let Some(&i) = open.iter().min_by(|&&a, &&b| by_need(claims, &got, a, b)) {
        let more = table.take(i);
        got[i] += u32::from(more);
        if !more || got[i] == claims[i].want {
            open.retain(|&o| o != i);
        }
    }
    got.iter().enumerate().map(|(i, &slots)| Share { slots, limit: slots + table.free_for(i) }).collect()
}

fn by_need(claims: &[Claim], got: &[u32], a: usize, b: usize) -> Ordering {
    let next = |i: usize| u64::from(got[i]) + 1;
    let weight = |i: usize| u64::from(claims[i].weight.max(1));
    (next(a) * weight(b)).cmp(&(next(b) * weight(a))).then(a.cmp(&b))
}

/// Who holds how many slots of which group.
struct Table<'a> {
    groups: &'a [Group],
    free: Vec<u32>,
    /// By claim, then by group.
    held: Vec<Vec<u32>>,
}

impl<'a> Table<'a> {
    fn new(groups: &'a [Group], claims: usize) -> Table<'a> {
        let free = groups.iter().map(|g| g.slots).collect();
        Table { groups, free, held: vec![vec![0; groups.len()]; claims] }
    }

    fn free_for(&self, claim: usize) -> u32 {
        self.groups.iter().zip(&self.free).filter(|(g, _)| g.users.contains(&claim)).map(|(_, free)| free).sum()
    }

    /// Gives `claim` one more slot. If its groups are full, others move to
    /// their other groups, but never lose a slot. Returns whether it worked.
    fn take(&mut self, claim: usize) -> bool {
        // For each visited group: who wants a slot there, and which group it leaves.
        let mut visited: Vec<Option<(usize, Option<usize>)>> = vec![None; self.groups.len()];
        let mut queue = VecDeque::new();
        self.visit(claim, None, &mut visited, &mut queue);
        while let Some(g) = queue.pop_front() {
            if self.free[g] > 0 {
                self.free[g] -= 1;
                self.shift(g, &visited);
                return true;
            }
            for holder in (0..self.held.len()).filter(|&c| self.held[c][g] > 0) {
                self.visit(holder, Some(g), &mut visited, &mut queue);
            }
        }
        false
    }

    fn visit(
        &self,
        claim: usize,
        leaves: Option<usize>,
        visited: &mut [Option<(usize, Option<usize>)>],
        queue: &mut VecDeque<usize>,
    ) {
        for (g, group) in self.groups.iter().enumerate() {
            if visited[g].is_none() && group.users.contains(&claim) {
                visited[g] = Some((claim, leaves));
                queue.push_back(g);
            }
        }
    }

    /// Moves everybody on the way to the free slot in `last`.
    fn shift(&mut self, last: usize, visited: &[Option<(usize, Option<usize>)>]) {
        let mut group = Some(last);
        while let Some((g, (claim, leaves))) = group.and_then(|g| Some((g, visited[g]?))) {
            self.held[claim][g] += 1;
            if let Some(old) = leaves {
                self.held[claim][old] -= 1;
            }
            group = leaves;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(weight: u32, want: u32) -> Claim {
        Claim { weight, want }
    }

    fn g(slots: u32, users: &[usize]) -> Group {
        Group { slots, users: users.to_vec() }
    }

    /// The limits if all claims use the same slots.
    fn limits(total: u32, claims: &[Claim]) -> Vec<u32> {
        let all: Vec<usize> = (0..claims.len()).collect();
        shares(&[g(total, &all)], claims).iter().map(|s| s.limit).collect()
    }

    fn slots(groups: &[Group], claims: &[Claim]) -> Vec<u32> {
        shares(groups, claims).iter().map(|s| s.slots).collect()
    }

    #[test]
    fn equal_priorities_split_evenly() {
        assert_eq!(limits(10, &[c(1, 100), c(1, 100)]), [5, 5]);
        assert_eq!(limits(9, &[c(1, 100), c(1, 100)]), [5, 4]);
    }

    #[test]
    fn priorities_weight_the_split() {
        assert_eq!(limits(12, &[c(3, 100), c(1, 100)]), [9, 3]);
    }

    #[test]
    fn unused_share_goes_to_the_others() {
        // The first wants 2 of its 5; the second gets the other 8.
        assert_eq!(limits(10, &[c(1, 2), c(1, 100)]), [2, 8]);
        // Three-way: small claim satisfied, the rest split by weight.
        assert_eq!(limits(20, &[c(1, 2), c(1, 100), c(2, 100)]), [2, 6, 12]);
    }

    #[test]
    fn idle_capacity_is_added_to_every_limit() {
        // Together they want 5 of 10: each may grow into the 5 idle slots.
        assert_eq!(limits(10, &[c(1, 3), c(1, 2)]), [8, 7]);
        // An idle initiator may use whatever nobody claims.
        assert_eq!(limits(10, &[c(1, 0), c(1, 4)]), [6, 10]);
    }

    #[test]
    fn edge_cases() {
        assert!(limits(10, &[]).is_empty());
        assert_eq!(limits(0, &[c(1, 5), c(1, 5)]), [0, 0]);
        assert_eq!(slots(&[], &[c(1, 5)]), [0]);
        // More initiators than slots: rounding never hands out more than there is.
        assert_eq!(limits(2, &[c(1, 9), c(1, 9), c(1, 9)]).iter().sum::<u32>(), 2);
        // Weight 0 is treated as 1.
        assert_eq!(limits(4, &[c(0, 9), c(1, 9)]), [2, 2]);
    }

    #[test]
    fn who_has_other_helpers_leaves_the_shared_ones() {
        // The second can also use 4 slots of its own: both get 4.
        assert_eq!(slots(&[g(4, &[0, 1]), g(4, &[1])], &[c(1, 100), c(1, 100)]), [4, 4]);
        // Its own slots are not enough for its share: it gets some shared ones.
        assert_eq!(slots(&[g(6, &[0, 1]), g(2, &[1])], &[c(1, 100), c(1, 100)]), [4, 4]);
    }

    #[test]
    fn no_slot_stays_idle_in_a_chain_of_pools() {
        let groups = [g(4, &[0, 1]), g(4, &[1, 2]), g(4, &[2, 3])];
        assert_eq!(slots(&groups, &[c(1, 4), c(1, 4), c(1, 4), c(1, 0)]), [4, 4, 4, 0]);
    }

    #[test]
    fn idle_slots_only_count_for_those_who_reach_them() {
        let s = shares(&[g(2, &[0]), g(8, &[1])], &[c(1, 5), c(1, 3)]);
        assert_eq!(s, [Share { slots: 2, limit: 2 }, Share { slots: 3, limit: 8 }]);
    }
}
