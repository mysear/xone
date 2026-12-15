//! Static identities are hints for the owner, never tradable graph edges.
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Instant,
};
use xone_config::Chain;
use xone_domain::{err, Result};
use xone_routing::{Budget, Graph};
use xone_state_replica::QuoteView;

type Destinations = BTreeMap<Arc<str>, Vec<Arc<str>>>;

#[derive(Default)]
pub(super) struct Index(BTreeMap<Arc<str>, Destinations>);

#[derive(Debug, Default)]
pub(super) struct Demand {
    pub ids: Vec<String>,
    pub truncated: bool,
}

impl Index {
    pub(super) fn new(chain: &Chain) -> Self {
        let mut index = Self::default();
        for pool in &chain.pools {
            let id: Arc<str> = Arc::from(pool.id.as_str());
            let Some(multi) = &pool.multi_asset else {
                index.group(&id, [&*pool.token0, &*pool.token1]);
                continue;
            };
            // Mirror the *possible* pairs in Graph::build. The owner still
            // has to prove dependencies and both directions at the new cut.
            let bpt = matches!(
                pool.protocol.as_str(),
                xone_domain::managed_v2_bpt_state::PROTOCOL
                    | xone_domain::managed_v2_circuit_state::PROTOCOL
            );
            let tokens = multi
                .tokens
                .iter()
                .map(|asset| asset.token.as_str())
                .filter(|t| pool.protocol != "balancer-v2-composable-regular" || *t != pool.id);
            index.group(&id, tokens.chain(bpt.then_some(pool.id.as_str())));
            if multi.enable_underlying && pool.protocol == "curve-metausd-direct" {
                index.group(
                    &id,
                    std::iter::once(pool.token0.as_str())
                        .chain(xone_domain::curve_meta_state::BASE_COINS),
                );
            }
        }
        index
    }

    fn group<'a>(&mut self, id: &Arc<str>, tokens: impl IntoIterator<Item = &'a str>) {
        // Share strings across pairs. The configuration bounds the size of
        // each group. A direct lookup never walks other destinations.
        let tokens: Vec<Arc<str>> = tokens.into_iter().map(Arc::from).collect();
        for from in &tokens {
            let outgoing = self.0.entry(from.clone()).or_default();
            for to in &tokens {
                if from != to {
                    let ids = outgoing.entry(to.clone()).or_default();
                    if ids.last() != Some(id) {
                        ids.push(id.clone());
                    }
                }
            }
        }
    }

    pub(super) fn missing(
        &self,
        view: &QuoteView,
        sell: &str,
        buy: &str,
        budget: &Budget,
        deadline: Instant,
    ) -> Result<Demand> {
        self.search(&view.graph, sell, buy, budget, deadline)
    }

    fn search(
        &self,
        graph: &Graph,
        sell: &str,
        buy: &str,
        budget: &Budget,
        deadline: Instant,
    ) -> Result<Demand> {
        if sell == buy || self.0.is_empty() {
            return Ok(Demand::default());
        }
        let mut walk = Walk {
            index: self,
            graph,
            buy,
            deadline,
            left: *budget,
            tokens: vec![sell],
            pools: Vec::new(),
            pending: Vec::new(),
            demand: BTreeSet::new(),
            truncated: false,
        };
        walk.visit(sell)?;
        Ok(Demand {
            ids: walk.demand.into_iter().map(str::to_owned).collect(),
            truncated: walk.truncated,
        })
    }
}

struct Walk<'a> {
    index: &'a Index,
    graph: &'a Graph,
    buy: &'a str,
    deadline: Instant,
    left: Budget,
    tokens: Vec<&'a str>,
    pools: Vec<&'a str>,
    pending: Vec<&'a str>,
    demand: BTreeSet<&'a str>,
    truncated: bool,
}

impl<'a> Walk<'a> {
    fn expand(&mut self) -> Result<bool> {
        if Instant::now() >= self.deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        if self.left.max_expansions == 0 || self.left.max_candidates == 0 {
            self.truncated = true;
            return Ok(false);
        }
        self.left.max_expansions -= 1;
        Ok(true)
    }

    fn include(&mut self, last: Option<&'a str>) {
        let count = self.demand.len();
        self.demand.extend(self.pending.iter().copied().chain(last));
        if self.demand.len() > count {
            self.left.max_candidates -= 1;
        }
    }

    fn visit(&mut self, from: &'a str) -> Result<()> {
        let buy = self.buy;
        let outgoing = self.index.0.get(from);
        // Prefer completing the path to adding a hop. Only absent hints
        // qualify: a published pool may have no usable directions.
        if let Some(ids) = outgoing.and_then(|d| d.get(buy)) {
            for id in ids {
                if !self.expand()? {
                    return Ok(());
                }
                if !self.pools.contains(&id.as_ref()) && self.graph.pool_position(id).is_none() {
                    self.include(Some(id));
                }
            }
        }
        if !self.pending.is_empty() {
            for edge in self.graph.edges_between(from, buy) {
                if !self.expand()? {
                    return Ok(());
                }
                if !self.pools.contains(&edge.pool_id.as_str()) {
                    self.include(None);
                    break;
                }
            }
        }
        if self.tokens.len() >= self.left.max_hops {
            return Ok(());
        }

        // A path may combine missing hints with already published edges.
        // The validated routing budget limits recursion to four hops.
        let hints = outgoing
            .into_iter()
            .flatten()
            .filter(|(to, _)| to.as_ref() != buy)
            .flat_map(|(to, ids)| ids.iter().map(move |id| (to.as_ref(), id.as_ref(), true)));
        let live = self
            .graph
            .adjacency
            .get(from)
            .into_iter()
            .flat_map(|edges| edges.iter())
            .map(|edge| (edge.to.as_str(), edge.pool_id.as_str(), false));
        for (to, id, hint) in hints.chain(live) {
            if !self.expand()? {
                break;
            }
            if to == buy
                || self.tokens.contains(&to)
                || self.pools.contains(&id)
                || (hint && self.graph.pool_position(id).is_some())
            {
                continue;
            }
            if hint {
                self.pending.push(id);
            }
            self.tokens.push(to);
            self.pools.push(id);
            self.visit(to)?;
            self.pools.pop();
            self.tokens.pop();
            if hint {
                self.pending.pop();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn budget() -> Budget {
        Budget {
            max_hops: 3,
            max_expansions: 100,
            max_candidates: 16,
            split_parts: 1,
        }
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    #[test]
    fn bounded_search_requests_only_missing_pools_on_complete_paths() {
        let mut index = Index::default();
        index.group(&"z".into(), ["A", "B"]);
        index.group(&"a".into(), ["B", "C"]);
        index.group(&"dead".into(), ["A", "X"]);
        index.group(&"back".into(), ["X", "A"]);
        index.group(&"isolated".into(), ["T", "U"]);
        index.group(&"direct".into(), ["A", "C"]);
        let graph = Graph::default();
        let run = |limits: Budget| index.search(&graph, "A", "C", &limits, deadline()).unwrap();
        let full = run(budget());
        assert_eq!(full.ids, ["a", "direct", "z"]);
        assert!(!full.truncated);
        let direct = run(Budget {
            max_hops: 1,
            ..budget()
        });
        assert_eq!(direct.ids, ["direct"]);
        assert!(!direct.truncated);
        for clipped in [
            run(Budget {
                max_candidates: 1,
                ..budget()
            }),
            run(Budget {
                max_expansions: 1,
                ..budget()
            }),
        ] {
            assert_eq!(clipped.ids, ["direct"]);
            assert!(clipped.truncated);
        }
        assert_eq!(
            index
                .search(&graph, "A", "C", &budget(), Instant::now())
                .unwrap_err()
                .0,
            "BUDGET_EXHAUSTED"
        );
    }

    #[test]
    fn live_hops_complete_missing_paths_in_both_directions() {
        let snapshot: xone_domain::Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        let graph = Graph::build(&snapshot.pools[..1]).unwrap();
        let mut index = Index::default();
        index.group(&snapshot.pools[0].pool_id.as_str().into(), ["A", "B"]);
        index.group(&"missing".into(), ["B", "C"]);
        for (from, to) in [("A", "C"), ("C", "A")] {
            assert_eq!(
                index
                    .search(&graph, from, to, &budget(), deadline())
                    .unwrap()
                    .ids,
                ["missing"]
            );
        }
        assert!(index
            .search(&graph, "A", "B", &budget(), deadline())
            .unwrap()
            .ids
            .is_empty());
    }

    #[test]
    fn composable_regular_excludes_pool_token_and_supports_other_pairs() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../../../config/config-test.yaml")).unwrap();
        let mut chain: Chain = serde_json::from_value(config["chains"][0].clone()).unwrap();
        let tokens =
            ["A", "B", "C", "lp"].map(|token| json!({"token":token,"expected_code_sha256":""}));
        chain.pools.push(serde_json::from_value(json!({
            "id":"lp", "protocol":"balancer-v2-composable-regular", "token0":"A", "token1":"B",
            "program_id":"", "accounts":[], "fee_numerator":3, "fee_denominator":1000,
            "multi_asset":{"tokens":tokens, "expected_code_sha256":"", "token_policy":"standard"}
        })).unwrap());
        let index = Index::new(&chain);
        assert_eq!(
            index
                .search(&Graph::default(), "C", "B", &budget(), deadline())
                .unwrap()
                .ids,
            ["lp"]
        );
        assert!(index
            .search(&Graph::default(), "lp", "B", &budget(), deadline())
            .unwrap()
            .ids
            .is_empty());
    }
}
