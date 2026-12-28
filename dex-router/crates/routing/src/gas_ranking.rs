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
    let mut path_limit_hit = false;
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
            if unique.len() < MAX_FEE_PROBE_PATHS {
                unique.push(quote);
            } else {
                path_limit_hit = true;
                // Keep the best gross routes in a bounded working set. The
                // edge tie-break makes the retained set deterministic.
                let better = |left: &Q, right: &Q| {
                    let gross = amount(left).cmp(amount(right));
                    if reverse {
                        gross
                            .reverse()
                            .then_with(|| edges(left).cmp(edges(right)).reverse())
                    } else {
                        gross.then_with(|| edges(left).cmp(edges(right)).reverse())
                    }
                };
                let (worst, _) = unique
                    .iter()
                    .enumerate()
                    .min_by(|(_, left), (_, right)| better(left, right))
                    .expect("retained set is full");
                if better(quote, unique[worst]).is_gt() {
                    unique[worst] = quote;
                }
            }
        }
    }
    // The callback contract prices a prefix. Keep that prefix deterministic
    // in gross order even when no path limit was hit.
    unique.sort_by(|left, right| {
        let gross = amount(left).cmp(amount(right));
        if reverse {
            gross.then_with(|| edges(left).cmp(edges(right)))
        } else {
            gross.reverse().then_with(|| edges(left).cmp(edges(right)))
        }
    });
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
        return Ok(Ranking {
            path_limit_hit,
            ..Ranking::default()
        });
    };
    if fees.len() < 2 || fees.len() > unique.len() {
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
        path_limit_hit,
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
            let mut callbacks = 0;
            let quotes = routes
                .iter()
                .take(count)
                .flat_map(|q| [Some(q), None, Some(q)]);
            let ranking = rank(
                quotes.inspect(|_| scanned += 1),
                &mut |batch| {
                    callbacks += 1;
                    assert_eq!(batch.len(), if limit_hit { MAX_FEE_PROBE_PATHS } else { 2 });
                    Ok(Some(vec![gross.clone(); batch.len()]))
                },
                |q| &q.0,
                |q| &q.1,
                false,
                &execution,
                deadline,
            )
            .unwrap();
            assert_eq!(ranking.applied(), limit_hit && !deadline_hit);
            assert_eq!(ranking.path_limit_hit, limit_hit);
            assert_eq!(ranking.deadline_hit, deadline_hit);
            if limit_hit {
                assert_eq!(scanned, 3 * (MAX_FEE_PROBE_PATHS + 1));
                assert_eq!(callbacks, 1);
                assert!(ranking.applied());
            } else if !deadline_hit {
                assert_eq!(callbacks, 0);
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
        let unavailable = rank(
            routes.iter().take(MAX_FEE_PROBE_PATHS + 1).map(Some),
            &mut |_| Ok(None),
            |q| &q.0,
            |q| &q.1,
            false,
            &execution,
            cutoff,
        )
        .unwrap();
        assert!(unavailable.path_limit_hit);
        assert!(!unavailable.applied());
        let callback_error = rank(
            routes.iter().take(MAX_FEE_PROBE_PATHS + 1).map(Some),
            &mut |_| Err(err("FEE_CALLBACK_ERROR")),
            |q| &q.0,
            |q| &q.1,
            false,
            &execution,
            cutoff,
        )
        .err()
        .unwrap();
        assert_eq!(callback_error.0, "FEE_CALLBACK_ERROR");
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

    #[test]
    fn oversized_probe_keeps_the_best_gross_routes_in_both_directions() {
        let execution = SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        };
        for count in [33usize, 64, 200] {
            let routes: Vec<_> = (0..count)
                .map(|id| {
                    let edge = Edge {
                        pool_id: format!("{id:03}"),
                        protocol: "uniswap-v2".into(),
                        from_token: None,
                        to: "out".into(),
                        zero_for_one: true,
                        orca_two_hop: false,
                    };
                    // Deliberate ties exercise the Edge Ord tie-break.
                    let gross = Amount(((id / 2) as u64 + 1).into());
                    (vec![edge], gross)
                })
                .collect();
            for reverse in [false, true] {
                let mut calls = 0;
                let mut callback_len = 0;
                let ranking = rank(
                    routes.iter().map(Some),
                    &mut |batch| {
                        calls += 1;
                        callback_len = batch.len();
                        Ok(Some(vec![Amount::zero(); batch.len()]))
                    },
                    |q| &q.0,
                    |q| &q.1,
                    reverse,
                    &execution,
                    Instant::now() + std::time::Duration::from_secs(10),
                )
                .unwrap();
                assert_eq!(calls, 1);
                assert_eq!(callback_len, MAX_FEE_PROBE_PATHS);
                assert!(ranking.path_limit_hit);
                assert!(ranking.applied());

                let mut expected: Vec<_> = routes.iter().collect();
                expected.sort_by(|left, right| {
                    let gross = left.1.cmp(&right.1);
                    if reverse {
                        gross.then_with(|| left.0.cmp(&right.0))
                    } else {
                        gross.reverse().then_with(|| left.0.cmp(&right.0))
                    }
                });
                expected.truncate(MAX_FEE_PROBE_PATHS);
                let expected: BTreeSet<_> = expected.into_iter().map(|q| q.0.clone()).collect();
                let actual: BTreeSet<_> = ranking.objectives.keys().cloned().collect();
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn fee_callback_prices_only_the_gross_ordered_prefix() {
        let execution = SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        };
        let routes: Vec<_> = (0..4u64)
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
                    Amount((100 + id).into()),
                )
            })
            .collect();
        let mut callback_count = 0;
        let ranking = rank(
            routes.iter().map(Some),
            &mut |batch| {
                callback_count += 1;
                assert_eq!(
                    batch
                        .iter()
                        .map(|q| q.0[0].pool_id.as_str())
                        .collect::<Vec<_>>(),
                    ["3", "2", "1", "0"]
                );
                Ok(Some(vec![Amount(1u64.into()), Amount(2u64.into())]))
            },
            |q| &q.0,
            |q| &q.1,
            false,
            &execution,
            Instant::now() + std::time::Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(callback_count, 1);
        assert_eq!(ranking.objectives.len(), 2);
        assert!(ranking.objectives.contains_key(&routes[3].0));
        assert!(ranking.objectives.contains_key(&routes[2].0));
        assert!(!ranking.objectives.contains_key(&routes[1].0));
    }

    #[test]
    fn fee_callback_rejects_prefixes_shorter_than_two_or_longer_than_batch() {
        let execution = SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        };
        let routes: Vec<_> = (0..3u64)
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
                    Amount((100 + id).into()),
                )
            })
            .collect();
        for fees in [vec![Amount(1u64.into())], vec![Amount(1u64.into()); 4]] {
            let error = rank(
                routes.iter().map(Some),
                &mut |_| Ok(Some(fees.clone())),
                |q| &q.0,
                |q| &q.1,
                false,
                &execution,
                Instant::now() + std::time::Duration::from_secs(10),
            )
            .err()
            .unwrap();
            assert_eq!(error.0, "CANDIDATE_FEE_COUNT_MISMATCH");
        }
    }

    #[test]
    fn randomized_shortlist_matches_full_sort_reference() {
        fn next(state: &mut u64) -> u64 {
            *state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            *state
        }
        let execution = SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        };
        let mut state = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..500 {
            let count = (next(&mut state) % 80 + 1) as usize;
            let routes: Vec<_> = (0..count)
                .map(|id| {
                    let edge = Edge {
                        pool_id: format!("{id:03}"),
                        protocol: "uniswap-v2".into(),
                        from_token: None,
                        to: "out".into(),
                        zero_for_one: true,
                        orca_two_hop: false,
                    };
                    (vec![edge], Amount((next(&mut state) % 2_000).into()))
                })
                .collect();
            let reverse = next(&mut state) & 1 == 1;
            let mut quotes = Vec::new();
            for route in &routes {
                quotes.push(Some(route));
                if next(&mut state) & 1 == 1 {
                    quotes.push(None);
                }
                if next(&mut state) % 3 == 0 {
                    quotes.push(Some(route));
                }
            }
            let fee_for = |q: &(Vec<Edge>, Amount)| {
                let id = q.0[0].pool_id.parse::<u64>().unwrap();
                Amount(if id % 3 == 0 {
                    4_000u64.into()
                } else {
                    ((id * 31 + 7) % 97).into()
                })
            };
            let requested_k = (next(&mut state) as usize % (MAX_FEE_PROBE_PATHS - 1)) + 2;
            let mut calls = 0;
            let ranking = rank(
                quotes.iter().map(|q| q.map(|q| &*q)),
                &mut |batch| {
                    calls += 1;
                    let k = requested_k.min(batch.len());
                    Ok(Some(batch.iter().take(k).map(|q| fee_for(q)).collect()))
                },
                |q| &q.0,
                |q| &q.1,
                reverse,
                &execution,
                Instant::now() + std::time::Duration::from_secs(10),
            )
            .unwrap();

            let mut distinct: Vec<_> = quotes.iter().filter_map(|q| *q).collect();
            distinct.sort_by(|left, right| left.0.cmp(&right.0));
            distinct.dedup_by(|left, right| left.0 == right.0);
            let path_limit = distinct.len() > MAX_FEE_PROBE_PATHS;
            if distinct.len() < 2 {
                assert_eq!(calls, 0);
                assert!(!ranking.applied());
                continue;
            }
            assert_eq!(calls, 1);
            assert_eq!(ranking.path_limit_hit, path_limit);
            distinct.sort_by(|left, right| {
                let gross = left.1.cmp(&right.1);
                if reverse {
                    gross.then_with(|| left.0.cmp(&right.0))
                } else {
                    gross.reverse().then_with(|| left.0.cmp(&right.0))
                }
            });
            distinct.truncate(MAX_FEE_PROBE_PATHS);
            distinct.truncate(requested_k.min(distinct.len()));
            let expected: BTreeMap<_, _> = distinct
                .iter()
                .map(|q| {
                    let gross = BigInt::from(q.1 .0.clone());
                    let fee = BigInt::from(fee_for(q).0);
                    (q.0.clone(), if reverse { fee + gross } else { fee - gross })
                })
                .collect();
            assert_eq!(ranking.objectives, expected);
            let expected_best = quotes
                .iter()
                .enumerate()
                .filter_map(|(i, q)| {
                    q.map(|q| (expected.get(&q.0), i))
                        .and_then(|(value, i)| value.map(|v| (v, i)))
                })
                .min()
                .map(|(_, i)| i);
            assert_eq!(
                ranking.best_retained(quotes.iter().map(|q| q.map(|q| q.0.as_slice()))),
                expected_best
            );
        }
    }
}
