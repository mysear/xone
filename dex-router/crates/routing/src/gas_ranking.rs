//! Pre-pruning comparison for executable full orders. Neither shard probes
//! nor a fee from another route are substitutes for a missing full-order fee.
use super::{Amount, Budget, CandidateCosts, Edge, Result, SearchExecution};
use num_bigint::BigInt;
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};
use xone_domain::err;

/// Maximum distinct executable full paths in a single pre-pruning fee probe.
pub const MAX_FEE_PROBE_PATHS: usize = 32;

#[derive(Default)]
pub(crate) struct Ranking {
    pub(crate) path_limit_hit: bool,
    pub(crate) deadline_hit: bool,
    // Lower is better. Use a signed difference for ExactIn even if the
    // entire output is worth less than the transaction fee.
    objectives: BTreeMap<Vec<Edge>, BigInt>,
}

impl Ranking {
    pub(crate) fn applied(&self) -> bool {
        !self.objectives.is_empty()
    }

    // Recompute the leader within the retained set. Split reservations can
    // displace the original winner, and a shard is not a priced whole order.
    pub(crate) fn best_retained<'a>(
        &self,
        paths: impl Iterator<Item = Option<&'a [Edge]>>,
    ) -> Option<usize> {
        if !self.applied() {
            return None;
        }
        paths
            .enumerate()
            .filter_map(|(i, edges)| self.objectives.get(edges?).map(|value| (value, i)))
            .min()
            .map(|(_, i)| i)
    }

    pub(crate) fn compare(&self, a: &[Edge], b: &[Edge]) -> Ordering {
        match (self.objectives.get(a), self.objectives.get(b)) {
            (Some(left), Some(right)) => left.cmp(right),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
    }

    // Keep the positions of partial fills unchanged. Stable insertion sort
    // moves only the priced slots (at most MAX_FEE_PROBE_PATHS distinct routes).
    pub(crate) fn order_full<T>(&self, candidates: &mut [T], edges: impl Fn(&T) -> &[Edge]) {
        if !self.applied() {
            return;
        }
        let mut slots = Vec::with_capacity(self.objectives.len());
        for i in 0..candidates.len() {
            if self.objectives.contains_key(edges(&candidates[i])) {
                slots.push(i);
                for pair in slots.windows(2).rev() {
                    let (a, b) = (pair[0], pair[1]);
                    if !self
                        .compare(edges(&candidates[a]), edges(&candidates[b]))
                        .is_gt()
                    {
                        break;
                    }
                    candidates.swap(a, b);
                }
            }
        }
    }

    // The gross fallback is already protected outside this slice. Preserve
    // every seed leg, even if this leaves no room for the best priced route.
    pub(crate) fn reserve<T>(
        &self,
        candidates: &mut [T],
        remaining: usize,
        cover: &BTreeMap<Vec<Edge>, Amount>,
        direct_slot: Option<usize>,
        edges: impl Fn(&T) -> &[Edge],
    ) -> Option<usize> {
        if remaining == 0 || candidates.len() <= remaining || !self.applied() {
            return None;
        }
        let best = self.objectives.values().min();
        let index = candidates
            .iter()
            .position(|candidate| self.objectives.get(edges(candidate)) == best)?;
        if index >= remaining {
            // Keep the best whole direct fill whenever another non-seed
            // slot exists. With only one free slot the fee winner wins.
            let slot = candidates[..remaining]
                .iter()
                .enumerate()
                .rposition(|(i, candidate)| {
                    Some(i) != direct_slot && !cover.contains_key(edges(candidate))
                })
                .or_else(|| direct_slot.filter(|&i| !cover.contains_key(edges(&candidates[i]))));
            let slot = slot?;
            candidates.swap(slot, index);
            return Some(slot);
        }
        Some(index)
    }
}

pub(crate) fn rank<'a, Q: 'a>(
    quotes: impl IntoIterator<Item = Option<&'a Q>>,
    costs: &mut CandidateCosts<'_, Q>,
    edges: impl Fn(&Q) -> &[Edge],
    amount: impl Fn(&Q) -> &Amount,
    reverse: bool,
    execution: &SearchExecution<'_>,
    cutoff: Instant,
) -> Result<Ranking> {
    let mut seen = BTreeSet::new();
    let mut unique = Vec::new();
    for candidate in quotes {
        execution.check_deadline()?;
        if unique.len() >= 2 && Instant::now() >= cutoff {
            return Ok(Ranking {
                deadline_hit: true,
                ..Ranking::default()
            });
        }
        let Some(quote) = candidate else { continue };
        if seen.insert(edges(quote)) {
            if unique.len() == MAX_FEE_PROBE_PATHS {
                return Ok(Ranking {
                    path_limit_hit: true,
                    ..Ranking::default()
                });
            }
            unique.push(quote);
        }
    }
    if unique.len() < 2 {
        return Ok(Ranking::default());
    }
    execution.check_deadline()?;
    if Instant::now() >= cutoff {
        return Ok(Ranking {
            deadline_hit: true,
            ..Ranking::default()
        });
    }
    let Some(fees) = costs(&unique)? else {
        return Ok(Ranking::default());
    };
    if fees.len() != unique.len() {
        return Err(err("CANDIDATE_FEE_COUNT_MISMATCH"));
    }
    let objectives = unique
        .into_iter()
        .zip(fees)
        .map(|(quote, fee)| {
            let gross = BigInt::from(amount(quote).0.clone());
            let fee = BigInt::from(fee.0);
            let value = if reverse { fee + gross } else { fee - gross };
            (edges(quote).to_vec(), value)
        })
        .collect();
    Ok(Ranking {
        objectives,
        ..Ranking::default()
    })
}

// Match retain_completed_pools' prefix identity. Two different destinations
// through one physical pool consume only one per-hop slot.
pub(crate) fn would_prune<T>(
    candidates: &[T],
    budget: Budget,
    execution: &SearchExecution<'_>,
    reverse: bool,
    edges: impl Fn(&T) -> &[Edge],
) -> Result<bool> {
    let pool_limit = execution.max_pools_per_hop.unwrap_or(usize::MAX);
    if candidates.len() <= pool_limit.min(budget.max_candidates) {
        return Ok(false);
    }
    let mut routes = BTreeSet::new();
    let mut prefixes = BTreeMap::new();
    for candidate in candidates {
        execution.check_deadline()?;
        let path = edges(candidate);
        if !routes.insert(path) {
            continue;
        }
        if routes.len() > budget.max_candidates {
            return Ok(true);
        }
        if candidates.len() > pool_limit {
            let mut prefix = Vec::new();
            for depth in 0..path.len() {
                let edge = &path[if reverse {
                    path.len() - 1 - depth
                } else {
                    depth
                }];
                let group = prefixes.entry(prefix.clone()).or_insert_with(BTreeSet::new);
                group.insert(&edge.pool_id);
                if group.len() > pool_limit {
                    return Ok(true);
                }
                prefix.push((&edge.pool_id, &edge.from_token, &edge.to));
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fee_winner_uses_a_spare_slot_before_displacing_the_only_direct_fill() {
        let edge = |id: &str| Edge {
            pool_id: id.into(),
            protocol: "uniswap-v2".into(),
            from_token: None,
            to: "out".into(),
            zero_for_one: true,
            orca_two_hop: false,
        };
        let fallback = [edge("gross"), edge("tail")];
        let shard = vec![edge("shard")];
        let winner = vec![edge("priced"), edge("tail")];
        let direct = vec![edge("direct")];
        let ranking = Ranking {
            objectives: BTreeMap::from([
                (winner.clone(), BigInt::from(1)),
                (direct.clone(), BigInt::from(2)),
            ]),
            ..Ranking::default()
        };
        for seed in [false, true] {
            let mut rows = [
                shard.clone(),
                vec![edge("partial")],
                winner.clone(),
                direct.clone(),
            ];
            let mut cover = BTreeMap::new();
            if seed {
                cover.insert(shard.clone(), Amount(1u32.into()));
            }
            let slot = crate::reserve_direct_fill(
                &mut rows,
                2,
                Some(&fallback),
                &cover,
                Vec::as_slice,
                |path| ranking.objectives.contains_key(path),
                |a, b| ranking.compare(a, b),
            );
            assert_eq!(slot, Some(1));
            let _ = ranking.reserve(&mut rows, 2, &cover, slot, Vec::as_slice);
            assert!(rows[..2].contains(&winner));
            assert!(rows[..2].contains(if seed { &shard } else { &direct }));
        }
    }

    #[test]
    fn callback_only_receives_distinct_bounded_full_orders() {
        let gross = Amount(1u32.into());
        let routes: Vec<_> = (0..=MAX_FEE_PROBE_PATHS)
            .map(|id| {
                (
                    vec![Edge {
                        pool_id: id.to_string(),
                        protocol: "uniswap-v2".into(),
                        from_token: None,
                        to: "out".into(),
                        zero_for_one: true,
                        orca_two_hop: false,
                    }],
                    gross.clone(),
                )
            })
            .collect();
        let execution = SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        };
        let expired = Instant::now();
        let cutoff = expired + std::time::Duration::from_secs(10);
        for (count, deadline, limit_hit, deadline_hit) in [
            (1, expired, false, false),
            (2, expired, false, true),
            (MAX_FEE_PROBE_PATHS + 1, cutoff, true, false),
        ] {
            let mut scanned = 0;
            let quotes = routes
                .iter()
                .take(count)
                .flat_map(|q| [Some(q), None, Some(q)]);
            let ranking = rank(
                quotes.inspect(|_| scanned += 1),
                &mut |_| panic!("unexpected callback"),
                |q| &q.0,
                |q| &q.1,
                false,
                &execution,
                deadline,
            )
            .unwrap();
            assert!(!ranking.applied());
            assert_eq!(ranking.path_limit_hit, limit_hit);
            assert_eq!(ranking.deadline_hit, deadline_hit);
            if limit_hit {
                assert_eq!(scanned, 3 * MAX_FEE_PROBE_PATHS + 1);
            }
        }
        let priced = rank(
            routes
                .iter()
                .take(MAX_FEE_PROBE_PATHS)
                .flat_map(|q| [Some(q), None, Some(q)]),
            &mut |batch| {
                assert_eq!(batch.len(), MAX_FEE_PROBE_PATHS);
                Ok(Some(vec![gross.clone(); batch.len()]))
            },
            |q| &q.0,
            |q| &q.1,
            true,
            &execution,
            cutoff,
        )
        .unwrap();
        assert!(priced.applied());
        assert!(!priced.path_limit_hit && !priced.deadline_hit);
        let error = rank(
            [Some(&routes[0]), Some(&routes[0]), Some(&routes[1])],
            &mut |q| {
                assert_eq!(q.len(), 2);
                Ok(Some(vec![gross.clone()]))
            },
            |q| &q.0,
            |q| &q.1,
            false,
            &execution,
            cutoff,
        )
        .err()
        .unwrap();
        assert_eq!(error.0, "CANDIDATE_FEE_COUNT_MISMATCH");
    }
}
