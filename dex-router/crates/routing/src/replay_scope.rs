use super::{
    exact_out::{self, ExactOutPathQuote, PreparedExactOutSnapshot},
    replay_owned_with_amounts, Amount, Edge, ExactInAmountTrace, Funds, Pool, PreparedExactInSnapshot,
    PreparedScopeIndex, Result,
};
use std::{collections::BTreeMap, mem, sync::Mutex};

type Bank = BTreeMap<String, Pool>;
type Blocked = BTreeMap<String, String>;
const MAX_SCOPES: usize = 8;
const MAX_CACHED_POOLS: usize = u32::BITS as usize;

#[derive(Default)]
pub(super) struct ScopeCache(Mutex<Vec<Entry>>);

#[derive(Default)]
struct Entry {
    key: Vec<Pool>,
    issuers: u32,
    start: Vec<Pool>,
    pools: Bank,
    blocked: Option<Blocked>,
}

impl Entry {
    fn reset(&mut self) {
        if self.pools.len() != self.start.len() {
            // A failed replay consumed the map.
            self.pools = self.start.iter().map(|p| (p.pool_id.clone(), p.clone())).collect();
        } else {
            // Replay only replaces existing values, so the sorted keys stay fixed.
            for ((id, pool), original) in self.pools.iter_mut().zip(&self.start) {
                debug_assert_eq!(id, &original.pool_id);
                pool.clone_from(original);
            }
        }
    }
}

/// Mutable state for one ordered allocation, or for independent probes on one path.
pub struct ReplayScope<'s, S> {
    snapshot: Option<&'s S>,
    mode: Mode<'s>,
    entry: Entry,
}

enum Mode<'s> {
    Owned,
    Allocation { cache: &'s ScopeCache, first: bool },
    Probe,
}

impl PreparedScopeIndex {
    pub(super) fn allocation<'s, 'p, S>(
        &'s self,
        snapshot: &'s S,
        paths: impl Iterator<Item = &'p [Edge]> + Clone,
    ) -> ReplayScope<'s, S> {
        // Only pool IDs and managed BPT issuers affect scope expansion.
        let seeds = paths.clone().flatten().flat_map(|edge| {
            let issuer = |id: &&str| self.managed && self.pools.get(*id)
                .and_then(|p| p.multi_asset.as_ref()).is_some_and(|s| s.managed_v2.is_some());
            std::iter::once((edge.pool_id.as_str(), false)).chain(
                [edge.from_token.as_deref(), Some(edge.to.as_str())]
                    .into_iter().flatten().filter(issuer).map(|id| (id, true)),
            )
        });
        let mut ids = [""; MAX_CACHED_POOLS];
        let mut len = 0;
        let mut issuers = 0;
        for (id, issuer) in seeds {
            if len == ids.len() {
                return ReplayScope::owned(self.scope_for_paths(paths), Some(snapshot));
            }
            ids[len] = id;
            // Only route pools contribute their own token0/token1 issuer dependencies.
            issuers |= u32::from(issuer) << len;
            len += 1;
        }
        let ids = &ids[..len];
        let hit = {
            let mut entries = self.cache.0.lock().expect("scope cache poisoned");
            entries.iter().rposition(|entry| {
                entry.issuers == issuers && entry.key.len() == len
                    && entry.key.iter().zip(ids).all(|(p, id)| p.pool_id == *id)
            }).map(|i| entries.remove(i))
        };
        let entry = if let Some(entry) = hit {
            entry
        } else {
            let pools = self.scope_for_paths(paths);
            if pools.len() > MAX_CACHED_POOLS {
                return ReplayScope::owned(pools, Some(snapshot));
            }
            let mut key = Vec::with_capacity(len);
            for &id in ids {
                let Some(pool) = pools.get(id) else {
                    return ReplayScope::owned(pools, Some(snapshot));
                };
                key.push(pool.clone());
            }
            Entry { key, issuers, start: pools.values().cloned().collect(), pools, blocked: None }
        };
        let mode = Mode::Allocation { cache: &self.cache, first: true };
        ReplayScope { snapshot: Some(snapshot), mode, entry }
    }
}

impl<'s, S> ReplayScope<'s, S> {
    pub fn owned(pools: Bank, snapshot: Option<&'s S>) -> Self {
        Self { snapshot, mode: Mode::Owned, entry: Entry { pools, ..Entry::default() } }
    }

    pub(super) fn probe(snapshot: &'s S, pools: Bank, blocked: Blocked) -> Self {
        let start = pools.values().cloned().collect();
        let entry = Entry { start, pools, blocked: Some(blocked), ..Entry::default() };
        Self { snapshot: Some(snapshot), mode: Mode::Probe, entry }
    }

    pub fn pools(&self) -> &Bank {
        &self.entry.pools
    }

    fn run<Q>(
        &mut self,
        check: fn(&S, &Bank) -> Result<Blocked>,
        replay: impl FnOnce(Bank, Option<&Blocked>) -> Result<(Q, Bank)>,
    ) -> Result<Q> {
        let entry = &mut self.entry;
        let blocked = match &mut self.mode {
            // Only the first leg sees the identical, immutable checked scope.
            Mode::Allocation { first, .. } if *first => {
                if entry.blocked.is_none() {
                    entry.blocked = Some(check(self.snapshot.unwrap(), &entry.pools)?);
                }
                *first = false;
                entry.blocked.as_ref()
            }
            Mode::Allocation { first: false, .. } => {
                // A prior leg may have changed shared state, so retain the original
                // validation order for every later leg.
                entry.blocked = Some(check(self.snapshot.unwrap(), &entry.pools)?);
                entry.blocked.as_ref()
            }
            Mode::Probe => entry.blocked.as_ref(),
            _ => None,
        };
        let result = replay(mem::take(&mut entry.pools), blocked);
        let quote = result.map(|(quote, pools)| {
            entry.pools = pools;
            quote
        });
        if matches!(self.mode, Mode::Probe) {
            // Grid probes always restart from the snapshot, including after an error.
            entry.reset();
        }
        quote
    }
}

impl<S> Drop for ReplayScope<'_, S> {
    fn drop(&mut self) {
        let Mode::Allocation { cache, .. } = self.mode else { return };
        if self.entry.pools.len() != self.entry.start.len() {
            return;
        }
        self.entry.reset();
        let mut entries = cache.0.lock().expect("scope cache poisoned");
        if entries.len() == MAX_SCOPES {
            entries.remove(0);
        }
        entries.push(mem::take(&mut self.entry));
    }
}

impl ReplayScope<'_, PreparedExactInSnapshot> {
    pub fn replay_in(
        &mut self,
        edges: &[Edge],
        amount: &Amount,
        funds: Option<Funds<'_>>,
        trace: Option<&mut ExactInAmountTrace>,
    ) -> Result<Amount> {
        let snapshot = self.snapshot;
        self.run(PreparedExactInSnapshot::check_scope, |pools, blocked| match (snapshot, blocked) {
            (Some(s), Some(b)) => s.replay_owned_with_blocked(pools, b, edges, amount, funds, trace),
            (Some(s), None) => s.replay_owned(pools, edges, amount, funds, trace),
            (None, _) => replay_owned_with_amounts(pools, edges, amount, funds, trace),
        })
    }
}

impl ReplayScope<'_, PreparedExactOutSnapshot> {
    pub fn replay_out(
        &mut self,
        edges: &[Edge],
        amount: &Amount,
        funds: Option<Funds<'_>>,
    ) -> Result<ExactOutPathQuote> {
        self.replay_out_deferred(edges, amount, funds).map(exact_out::ExactOutReplay::into_quote)
    }

    pub fn replay_out_deferred<'a>(
        &mut self,
        edges: &'a [Edge],
        amount: &Amount,
        funds: Option<Funds<'_>>,
    ) -> Result<exact_out::ExactOutReplay<'a>> {
        let snapshot = self.snapshot;
        self.run(PreparedExactOutSnapshot::check_scope, |pools, blocked| match snapshot {
            Some(s) => s.replay_deferred(pools, blocked, edges, amount, funds),
            None => exact_out::evaluate_path_owned(pools, edges, amount, funds)
                .map(|(quote, state)| (exact_out::ExactOutReplay::owned(quote), state)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{exact_in_amount_trace, prepared_snapshot_tests::trident_pool};

    fn edge(pool: &Pool) -> Edge {
        Edge {
            orca_two_hop: false, from_token: None, protocol: pool.protocol.clone(),
            pool_id: pool.pool_id.clone(), zero_for_one: true, to: pool.token1.clone(),
        }
    }

    #[test]
    fn cached_scope_distinguishes_an_issuer_from_a_route_pool() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/managed-v2-bpt-pools.json"
        )).unwrap();
        let issuer: Pool = serde_json::from_value(fixture["banks"][0]["pools"][0]["pool"].clone()).unwrap();
        let mut nested = issuer.clone();
        nested.pool_id = issuer.token0.clone();
        nested.multi_asset.as_mut().unwrap().vault = "different-vault".into();
        let ordinary = crate::prepared_snapshot_tests::pool("ordinary", "A", "B");
        let mut recipient = edge(&ordinary);
        recipient.to = issuer.pool_id.clone();
        let via_issuer = [recipient];
        let via_pool = [edge(&ordinary), edge(&issuer)];
        let bank = [ordinary, issuer, nested].into_iter().map(|p| (p.pool_id.clone(), p)).collect();
        let index = PreparedScopeIndex::new(bank);
        for path in [via_issuer.as_slice(), via_pool.as_slice(), via_issuer.as_slice()] {
            let replay = index.allocation(&(), std::iter::once(path));
            assert_eq!(replay.pools(), &index.scope_for_paths([path]));
            assert_eq!(replay.pools().len(), path.len() + 1);
        }
    }

    #[test]
    fn cached_scope_does_not_reuse_different_route_pools() {
        let first = crate::prepared_snapshot_tests::pool("first", "A", "B");
        let second = crate::prepared_snapshot_tests::pool("second", "A", "B");
        let bank = [first.clone(), second.clone()]
            .into_iter()
            .map(|pool| (pool.pool_id.clone(), pool))
            .collect();
        let index = PreparedScopeIndex::new(bank);
        let first_path = [edge(&first)];
        let second_path = [edge(&second)];
        for path in [first_path.as_slice(), second_path.as_slice(), first_path.as_slice()] {
            let replay = index.allocation(&(), std::iter::once(path));
            assert_eq!(replay.pools(), &index.scope_for_paths([path]));
        }
    }

    #[test]
    fn cached_replays_match_owned_states_traces_and_errors() {
        let data: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/v2-exact-out.json"
        )).unwrap();
        let pools: Vec<Pool> = serde_json::from_value(data["cases"][0]["pools"].clone()).unwrap();
        let bank = pools.iter().map(|p| (p.pool_id.clone(), p.clone())).collect();
        let input = PreparedExactInSnapshot::new(&bank, None).unwrap();
        let output = PreparedExactOutSnapshot::new(&bank, None).unwrap();
        let via = [edge(&pools[0]), edge(&pools[1])];
        let direct = [edge(&pools[3])];
        let mut probe_in = input.probe_scope(&via);
        let mut probe_out = output.probe_scope(&via);
        let initial = input.scope_for_paths([via.as_slice()]);
        let mut seed = 0x4a78_1ea1_u32;
        for i in 0..48 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let amount = Amount(if i % 7 == 0 { 0 } else { 100 + seed % 10000 }.into());
            assert_eq!(probe_in.replay_in(&via, &amount, None, None),
                input.replay_owned_with_blocked(initial.clone(), &Blocked::new(), &via, &amount, None, None)
                    .map(|(q, _)| q));
            assert_eq!(probe_out.replay_out(&via, &amount, None),
                output.replay_owned_with_blocked(initial.clone(), &Blocked::new(), &via, &amount, None)
                    .map(|(q, _)| q));
            assert_eq!(probe_in.pools(), &initial);
            assert_eq!(probe_out.pools(), &initial);
            let paths = [via.as_slice(), direct.as_slice(), via.as_slice()];
            let mut a = input.allocation_scope(paths.into_iter());
            let mut b = output.allocation_scope(paths.into_iter());
            let mut reference_in = input.scope_for_paths(paths);
            let mut reference_out = output.scope_for_paths(paths);
            assert_eq!(a.pools(), &reference_in);
            assert_eq!(b.pools(), &reference_out);
            if i == 2 {
                assert!(a.entry.blocked.is_some() && b.entry.blocked.is_some());
            }
            for path in paths {
                let mut expected = exact_in_amount_trace(&reference_in, path, &amount);
                let mut actual = expected.clone();
                let result_in = input.replay_owned(reference_in, path, &amount, None, Some(&mut expected));
                let result_out = output.replay_owned(reference_out, path, &amount, None);
                let got_in = a.replay_in(path, &amount, None, Some(&mut actual));
                let got_out = b.replay_out(path, &amount, None);
                assert_eq!(got_in.as_ref(), result_in.as_ref().map(|(q, _)| q));
                assert_eq!(got_out.as_ref(), result_out.as_ref().map(|(q, _)| q));
                assert_eq!(actual, expected);
                if i % 7 == 0 {
                    assert!(got_in.is_err() && got_out.is_err());
                    break;
                }
                reference_in = result_in.unwrap().1;
                reference_out = result_out.unwrap().1;
                assert_eq!(a.pools(), &reference_in);
                assert_eq!(b.pools(), &reference_out);
            }
        }
    }

    #[test]
    fn changed_dependency_precedes_invalid_second_leg_on_cache_hits() {
        let address = |n: u32| format!("0x{n:040x}");
        let first = trident_pool(10, &address(1), &address(2));
        let second = trident_pool(11, &address(2), &address(3));
        let sibling = trident_pool(12, &address(2), &address(4));
        let path = [edge(&first), edge(&second)];
        let bank = [first, second, sibling.clone()].into_iter().map(|p| (p.pool_id.clone(), p)).collect();
        let input = PreparedExactInSnapshot::new(&bank, None).unwrap();
        let output = PreparedExactOutSnapshot::new(&bank, None).unwrap();
        let amount = Amount(1000u32.into());
        for i in 0..2 {
            let mut a = input.allocation_scope(std::iter::once(path.as_slice()));
            let mut b = output.allocation_scope(std::iter::once(path.as_slice()));
            a.replay_in(&path, &amount, None, None).unwrap();
            b.replay_out(&path, &amount, None).unwrap();
            if i == 0 {
                continue;
            }
            for state in [&mut a.entry.pools, &mut b.entry.pools] {
                state.get_mut(&sibling.pool_id).unwrap().trident_constant_product.as_mut()
                    .unwrap().tokens[0].base.0 += 1u8;
            }
            let err = "TRIDENT_BENTO_TOKEN_DEPENDENCY";
            assert_eq!(a.replay_in(&[], &amount, None, None).unwrap_err().0, err);
            assert_eq!(b.replay_out(&[], &amount, None).unwrap_err().0, err);
        }
    }
}
