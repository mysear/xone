use super::{route_state_access, route_state_conflicts, Edge, SharedState};
use num_bigint::BigUint;
use num_traits::Zero;
use std::collections::BTreeMap;
use xone_domain::{Amount, Pool, Result};

pub const MAX_SPLIT_PATHS: usize = 8;
pub const MAX_SPLIT_CAPACITY_ROUTES: usize = 128;
pub const MAX_SPLIT_CAPACITY_CHECKS: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitCapacityTermination {
    Complete,
    RouteLimit,
    CheckLimit,
}

#[derive(Debug)]
pub struct SplitCapacityResult {
    pub cover: Option<Vec<(usize, BigUint)>>,
    pub termination: SplitCapacityTermination,
}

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
) -> Result<SplitCapacityResult> {
    let max_splits = max_splits.min(MAX_SPLIT_PATHS);
    if max_splits < 2 || target.0.is_zero() {
        return Ok(SplitCapacityResult {
            cover: None,
            termination: SplitCapacityTermination::Complete,
        });
    }
    let mut candidates = Vec::new();
    let mut probes = probes.into_iter();
    for probe in probes.by_ref().take(MAX_SPLIT_CAPACITY_ROUTES) {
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
    let mut route_limit_hit = false;
    for probe in probes {
        check_deadline()?;
        if probe.amount.0.is_zero() {
            continue;
        }
        route_limit_hit = true;
        break;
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
        check_limit_hit: false,
    };
    if !search.find(0, &target.0, &BigUint::zero(), false)? {
        return Ok(SplitCapacityResult {
            cover: None,
            termination: if search.check_limit_hit {
                SplitCapacityTermination::CheckLimit
            } else if route_limit_hit {
                SplitCapacityTermination::RouteLimit
            } else {
                SplitCapacityTermination::Complete
            },
        });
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
    Ok(SplitCapacityResult {
        cover: Some(split),
        termination: SplitCapacityTermination::Complete,
    })
}

struct CapacitySearch<'a, 'b, F, P> {
    candidates: &'b [Candidate<'a>],
    input_limit: Option<&'b Amount>,
    max_splits: usize,
    checks_left: usize,
    check_deadline: F,
    check_partial_input: P,
    chosen: Vec<usize>,
    check_limit_hit: bool,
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
        let candidates = later.chain(0..from);
        for index in candidates {
            if self.checks_left == 0 {
                self.check_limit_hit = true;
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

#[cfg(test)]
mod tests {
    use super::*;
    use xone_domain::Amount;

    fn probes<'a>(amounts: &'a [Amount]) -> impl Iterator<Item = SplitCapacityProbe<'a>> {
        amounts
            .iter()
            .enumerate()
            .map(|(path, amount)| SplitCapacityProbe {
                path,
                amount,
                input: amount,
                edges: &[],
                first_only: false,
            })
    }

    #[test]
    fn reports_route_limit_only_when_no_cover_was_found() {
        let amounts = (0..129).map(|_| Amount(1u32.into())).collect::<Vec<_>>();
        let result = bounded_split_capacity(
            probes(&amounts),
            &Amount(1000u32.into()),
            None,
            2,
            |_| None,
            || Ok(()),
            |_, _, _| Ok(true),
        )
        .unwrap();
        assert_eq!(result.cover, None);
        assert_eq!(result.termination, SplitCapacityTermination::RouteLimit);
    }

    #[test]
    fn a_cover_is_complete_even_when_more_routes_exist() {
        let amounts = (0..129).map(|_| Amount(1u32.into())).collect::<Vec<_>>();
        let result = bounded_split_capacity(
            probes(&amounts),
            &Amount(2u32.into()),
            None,
            2,
            |_| None,
            || Ok(()),
            |_, _, _| Ok(true),
        )
        .unwrap();
        assert!(result.cover.is_some());
        assert_eq!(result.termination, SplitCapacityTermination::Complete);
    }

    #[test]
    fn exactly_128_routes_without_a_witness_are_complete() {
        let amounts = (0..MAX_SPLIT_CAPACITY_ROUTES)
            .map(|_| Amount(1u32.into()))
            .collect::<Vec<_>>();
        let result = bounded_split_capacity(
            probes(&amounts),
            &Amount(1000u32.into()),
            None,
            2,
            |_| None,
            || Ok(()),
            |_, _, _| Ok(true),
        )
        .unwrap();
        assert_eq!(result.cover, None);
        assert_eq!(result.termination, SplitCapacityTermination::Complete);
    }

    #[test]
    fn zero_amount_probes_still_consume_the_route_window() {
        let mut amounts = vec![Amount::zero(); 64];
        amounts.extend((0..64).map(|_| Amount(1u32.into())));
        amounts.push(Amount(1u32.into()));
        let result = bounded_split_capacity(
            probes(&amounts),
            &Amount(1000u32.into()),
            None,
            2,
            |_| None,
            || Ok(()),
            |_, _, _| Ok(true),
        )
        .unwrap();
        assert_eq!(result.cover, None);
        assert_eq!(result.termination, SplitCapacityTermination::RouteLimit);
    }

    fn no_deadline() -> Result<()> {
        Ok(())
    }

    fn allow_partial(_: usize, _: &BigUint, _: &BigUint) -> Result<bool> {
        Ok(true)
    }

    fn direct_search(
        candidate_count: usize,
    ) -> CapacitySearch<
        'static,
        'static,
        fn() -> Result<()>,
        fn(usize, &BigUint, &BigUint) -> Result<bool>,
    > {
        let amounts = Box::leak(
            (0..candidate_count)
                .map(|_| Amount(1u32.into()))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let candidates = Box::leak(
            amounts
                .iter()
                .enumerate()
                .map(|(path, amount)| Candidate {
                    probe: SplitCapacityProbe {
                        path,
                        amount,
                        input: amount,
                        edges: &[],
                        first_only: false,
                    },
                    access: BTreeMap::new(),
                    max_remaining: &amount.0,
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let maximum = Box::leak(Box::new(BigUint::from(2u8)));
        for candidate in candidates.iter_mut() {
            candidate.max_remaining = maximum;
        }
        CapacitySearch {
            candidates,
            input_limit: None,
            max_splits: 1,
            checks_left: MAX_SPLIT_CAPACITY_CHECKS,
            check_deadline: no_deadline,
            check_partial_input: allow_partial,
            chosen: Vec::new(),
            check_limit_hit: false,
        }
    }

    #[test]
    fn exactly_1024_checks_can_finish_without_a_limit_hit() {
        let mut search = direct_search(MAX_SPLIT_CAPACITY_CHECKS);
        assert!(!search.find(0, &BigUint::from(2u8), &BigUint::zero(), false).unwrap());
        assert!(!search.check_limit_hit);
    }

    #[test]
    fn the_1025th_check_is_reported_as_a_limit_hit() {
        let mut search = direct_search(MAX_SPLIT_CAPACITY_CHECKS + 1);
        assert!(!search.find(0, &BigUint::from(2u8), &BigUint::zero(), false).unwrap());
        assert!(search.check_limit_hit);
    }

    #[test]
    fn reports_check_limit_and_propagates_deadline_errors() {
        let amounts = (0..128).map(|_| Amount(100u32.into())).collect::<Vec<_>>();
        let result = bounded_split_capacity(
            probes(&amounts),
            &Amount(750u32.into()),
            Some(&Amount(750u32.into())),
            8,
            |_| None,
            || Ok(()),
            |_, _, _| Ok(false),
        )
        .unwrap();
        assert_eq!(result.termination, SplitCapacityTermination::CheckLimit);
        let error = bounded_split_capacity(
            probes(&amounts),
            &Amount(2u32.into()),
            None,
            2,
            |_| None,
            || Err(xone_domain::err("TEST_DEADLINE")),
            |_, _, _| Ok(true),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "TEST_DEADLINE");
    }
}
