use super::{route_state_access, route_state_conflicts, Edge, SharedState};
use num_bigint::BigUint;
use num_traits::Zero;
use std::collections::BTreeMap;
use xone_domain::{Amount, Pool, Result};

pub const MAX_SPLIT_PATHS: usize = 8;
pub const MAX_SPLIT_CAPACITY_ROUTES: usize = 128;
pub const MAX_SPLIT_CAPACITY_CHECKS: usize = 1024;

pub struct SplitCapacityProbe<'a> {
    pub path: usize,
    pub amount: &'a Amount,
    pub input: &'a Amount,
    pub edges: &'a [Edge],
    pub first_only: bool,
}

struct Candidate<'a> {
    probe: SplitCapacityProbe<'a>,
    access: BTreeMap<SharedState<'a>, bool>,
    max_remaining: &'a BigUint,
}

/// Find a small disjoint cover that greedy reservation missed. Quantities
/// are replay proposals, including when the final probe can be made smaller.
pub fn bounded_split_capacity<'a>(
    probes: impl IntoIterator<Item = SplitCapacityProbe<'a>>,
    target: &Amount,
    input_limit: Option<&Amount>,
    max_splits: usize,
    lookup: impl Fn(&str) -> Option<&'a Pool>,
    check_deadline: impl Fn() -> Result<()>,
    check_partial_input: impl FnMut(usize, &BigUint, &BigUint) -> Result<bool>,
) -> Result<Option<Vec<(usize, BigUint)>>> {
    let max_splits = max_splits.min(MAX_SPLIT_PATHS);
    if max_splits < 2 || target.0.is_zero() {
        return Ok(None);
    }
    let mut candidates = Vec::new();
    for probe in probes.into_iter().take(MAX_SPLIT_CAPACITY_ROUTES) {
        check_deadline()?;
        if probe.amount.0.is_zero() {
            continue;
        }
        candidates.push(Candidate {
            max_remaining: &probe.amount.0,
            access: route_state_access(probe.edges, &lookup),
            probe,
        });
    }
    let mut suffix_max = None;
    for candidate in candidates.iter_mut().rev() {
        let maximum = suffix_max.map_or(candidate.max_remaining, |prior| {
            Ord::max(prior, candidate.max_remaining)
        });
        candidate.max_remaining = maximum;
        suffix_max = Some(maximum);
    }
    let mut search = CapacitySearch {
        candidates: &candidates,
        input_limit,
        max_splits,
        checks_left: MAX_SPLIT_CAPACITY_CHECKS,
        check_deadline,
        check_partial_input,
        chosen: Vec::with_capacity(max_splits),
    };
    if !search.find(0, &target.0, &BigUint::zero(), false)? {
        return Ok(None);
    }
    let mut remaining = target.0.clone();
    let mut split = Vec::with_capacity(search.chosen.len());
    let mut first = 0;
    for index in search.chosen {
        let probe = &candidates[index].probe;
        let amount = probe.amount.0.clone().min(remaining.clone());
        remaining -= &amount;
        if probe.first_only {
            first = split.len();
        }
        split.push((probe.path, amount));
    }
    split[..=first].rotate_right(1);
    Ok(Some(split))
}

struct CapacitySearch<'a, 'b, F, P> {
    candidates: &'b [Candidate<'a>],
    input_limit: Option<&'b Amount>,
    max_splits: usize,
    checks_left: usize,
    check_deadline: F,
    check_partial_input: P,
    chosen: Vec<usize>,
}

impl<F, P> CapacitySearch<'_, '_, F, P>
where
    F: Fn() -> Result<()>,
    P: FnMut(usize, &BigUint, &BigUint) -> Result<bool>,
{
    fn find(
        &mut self,
        from: usize,
        remaining: &BigUint,
        used_input: &BigUint,
        has_first_only: bool,
    ) -> Result<bool> {
        let open_slots = self.max_splits - self.chosen.len();
        let candidates = self.candidates;
        let later = (from..candidates.len()).take_while(|&index| {
            candidates[index].max_remaining * open_slots >= *remaining
        });
        // Nonterminal shards are visited once per combination. Its terminal
        // shard can also be an earlier probe when it needs a smaller target.
        for index in later.chain(0..from) {
            if self.checks_left == 0 {
                break;
            }
            self.checks_left -= 1;
            (self.check_deadline)()?;
            let candidate = &self.candidates[index];
            let probe = &candidate.probe;
            let fills = probe.amount.0 >= *remaining;
            if (index < from && probe.amount.0 <= *remaining)
                || (fills && self.chosen.is_empty())
                || (!fills && open_slots == 1)
                || (probe.first_only && has_first_only)
                || self.chosen.iter().any(|&old| {
                    let previous = &self.candidates[old];
                    previous.probe.path == probe.path
                        || route_state_conflicts(&candidate.access, &previous.access)
                })
            {
                continue;
            }
            let input = used_input + &probe.input.0;
            if let Some(limit) = self.input_limit.filter(|limit| input > limit.0) {
                if probe.amount.0 <= *remaining || used_input >= &limit.0 {
                    continue;
                }
                let available = &limit.0 - used_input;
                if !(self.check_partial_input)(probe.path, remaining, &available)? {
                    continue;
                }
            }
            let first_only = has_first_only || probe.first_only;
            self.chosen.push(index);
            if fills || self.find(index + 1, &(remaining - &probe.amount.0), &input, first_only)? {
                return Ok(true);
            }
            self.chosen.pop();
        }
        Ok(false)
    }
}
