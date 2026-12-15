//! Pre-pruning comparison for executable full orders. Neither shard probes
//! nor a fee from another route are substitutes for a missing full-order fee.
use super::{Amount, Budget, CandidateCosts, Edge, Result, SearchExecution};
use num_bigint::BigInt;
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
};
use xone_domain::err;

const MAX_FULL_ORDERS: usize = 32;

#[derive(Default)]
pub(crate) struct Ranking {
    // Lower is better. Use a signed difference for ExactIn even if the
    // entire output is worth less than the transaction fee.
    objectives: BTreeMap<Vec<Edge>, BigInt>,
}

impl Ranking {
    pub(crate) fn applied(&self) -> bool {
        !self.objectives.is_empty()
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
    // moves only the priced slots (at most MAX_FULL_ORDERS distinct routes).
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
        edges: impl Fn(&T) -> &[Edge],
    ) {
        if remaining == 0 || candidates.len() <= remaining || !self.applied() {
            return;
        }
        let best = self.objectives.values().min();
        let Some(index) = candidates
            .iter()
            .position(|candidate| self.objectives.get(edges(candidate)) == best)
        else {
            return;
        };
        if index >= remaining {
            if let Some(slot) = candidates[..remaining]
                .iter()
                .rposition(|candidate| !cover.contains_key(edges(candidate)))
            {
                candidates.swap(slot, index);
            }
        }
    }
}

pub(crate) fn rank<Q>(
    quotes: &[&Q],
    costs: &mut CandidateCosts<'_, Q>,
    edges: impl Fn(&Q) -> &[Edge],
    amount: impl Fn(&Q) -> &Amount,
    reverse: bool,
) -> Result<Ranking> {
    let mut seen = BTreeSet::new();
    let mut unique = Vec::new();
    for &quote in quotes {
        if seen.insert(edges(quote)) {
            if unique.len() == MAX_FULL_ORDERS {
                return Ok(Ranking::default());
            }
            unique.push(quote);
        }
    }
    if unique.len() < 2 {
        return Ok(Ranking::default());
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
    Ok(Ranking { objectives })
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
    fn callback_only_receives_distinct_bounded_full_orders() {
        let gross = Amount(1u32.into());
        let routes: Vec<_> = (0..=MAX_FULL_ORDERS)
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
        let all = routes.iter().collect::<Vec<_>>();
        for quotes in [&all[..1], &all[..]] {
            let ranking = rank(
                quotes,
                &mut |_| panic!("unexpected callback"),
                |q| &q.0,
                |q| &q.1,
                false,
            )
            .unwrap();
            assert!(!ranking.applied());
        }
        let two = [all[0], all[0], all[1]];
        let error = rank(
            &two,
            &mut |q| {
                assert_eq!(q.len(), 2);
                Ok(Some(vec![gross.clone()]))
            },
            |q| &q.0,
            |q| &q.1,
            false,
        )
        .err()
        .unwrap();
        assert_eq!(error.0, "CANDIDATE_FEE_COUNT_MISMATCH");
    }
}
