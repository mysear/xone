use super::{Edge, Graph, Result, SearchExecution};
use std::collections::BTreeMap;

/// Two neighbors alone may be just the request's endpoints.
pub const MIN_INTERMEDIATE_DEGREE: usize = 3;

pub(super) fn stable(protocol: &str) -> bool {
    xone_domain::protocols::curve_exact_out_quote(protocol)
        || matches!(
            protocol,
            "aerodrome-v2-stable"
                | "velodrome-v2-stable"
                | "balancer-v2-stable2"
                | "balancer-v2-composable-regular"
                | xone_domain::multi_asset::COMPOSABLE_V6_PROTOCOL
        )
}

impl Graph {
    pub(super) fn degree(&self, token: &str) -> usize {
        self.intermediate_degrees.get(token).copied().unwrap_or(0)
    }

    pub(super) fn features(&self, path: &[Edge]) -> (bool, usize) {
        let stable = path.iter().any(|edge| stable(&edge.protocol));
        // Edges are in execution order for both search directions.
        let degree = path
            .iter()
            .take(path.len().saturating_sub(1))
            .map(|edge| self.degree(&edge.to))
            .max()
            .unwrap_or(0);
        (stable, degree)
    }
}

// Candidates are already ordered by actual probes. Break degree ties in
// that order. A protected path can itself provide either or both features.
#[derive(Default)]
pub(super) struct Preferred {
    stable: Option<usize>,
    connected_stable: Option<(usize, usize)>,
    hub: Option<usize>,
    degree: usize,
    covered_stable: bool,
    covered_degree: usize,
}

impl Preferred {
    pub(super) fn cover(&mut self, graph: &Graph, path: &[Edge]) {
        let (stable, degree) = graph.features(path);
        self.covered_stable |= stable;
        self.covered_degree = self.covered_degree.max(degree);
    }

    pub(super) fn consider(&mut self, graph: &Graph, path: &[Edge], id: usize) {
        let (stable, degree) = graph.features(path);
        if stable && self.stable.is_none() {
            self.stable = Some(id);
        }
        if stable && degree > 0 && self.connected_stable.is_none_or(|(best, _)| degree > best) {
            self.connected_stable = Some((degree, id));
        }
        if degree > self.degree {
            self.hub = Some(id);
            self.degree = degree;
        }
    }

    pub(super) fn slots(self, available: usize) -> impl Iterator<Item = usize> {
        // If both features are still missing, a single shared slot can
        // preserve both even when the leading stable route is direct.
        let combined = self
            .connected_stable
            .filter(|_| available == 1 && self.covered_degree == 0 && !self.covered_stable)
            .map(|(_, id)| id);
        [
            combined.or(self.stable.filter(|_| !self.covered_stable)),
            self.hub.filter(|_| self.degree > self.covered_degree),
        ]
        .into_iter()
        .flatten()
        .take(available)
    }
}

// The leading rate, full-size fallback and native continuation are reserved
// by the beam. Final pruning also protects split seeds and partial fills.
pub(super) fn reserve<T>(
    graph: &Graph,
    execution: &SearchExecution<'_>,
    rows: &mut [T],
    remaining: usize,
    fallback: Option<&[Edge]>,
    protected: impl Fn(usize, &T) -> bool,
    edges: impl Fn(&T) -> &[Edge],
    full: impl Fn(&T) -> bool,
) -> Result<Vec<usize>> {
    if remaining == 0 || remaining >= rows.len() {
        return Ok(Vec::new());
    }
    let mut preferred = Preferred::default();
    if let Some(path) = fallback {
        preferred.cover(graph, path);
    }
    let mut available = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        execution.check_deadline()?;
        if !full(row) {
            continue;
        }
        let path = edges(row);
        if i < remaining && protected(i, row) {
            preferred.cover(graph, path);
        } else {
            if i < remaining {
                available.push(i);
            }
            preferred.consider(graph, path, i);
        }
    }
    let mut chosen: Vec<_> = preferred.slots(available.len()).collect();
    chosen.dedup();
    available.retain(|i| !chosen.contains(i));
    for index in chosen {
        if index >= remaining {
            let Some(slot) = available.pop() else {
                break;
            };
            rows.swap(slot, index);
        }
    }
    // Only these whole-order slots may still be replaced at the final cut.
    Ok(available)
}

// The shared-flow optimizer requires complete V2 paths. Match the entire
// directed edge, not just the pool id. Quotes are already deduplicated and
// in execution order in both search directions. None denotes the separately
// retained gross fallback, which can itself provide one branch.
pub(super) fn reserve_shared<T>(
    execution: &SearchExecution<'_>,
    rows: &mut [T],
    remaining: usize,
    mut available: Vec<usize>,
    fallback: Option<&[Edge]>,
    edges: impl Fn(&T) -> &[Edge],
    full: impl Fn(&T) -> bool,
) -> Result<()> {
    if available.is_empty() {
        return Ok(());
    }
    let mut ends = [BTreeMap::new(), BTreeMap::new()];
    let mut pairs = [None, None];
    let paths = fallback.into_iter().map(|path| (None, path)).chain(
        rows.iter()
            .enumerate()
            .filter(|(_, row)| full(row))
            .map(|(i, row)| (Some(i), edges(row))),
    );
    for (i, path) in paths {
        execution.check_deadline()?;
        if path.len() < 2
            || !path.iter().all(|edge| {
                edge.protocol == xone_domain::v2_swap::PROFILE
                    && edge.from_token.is_none()
                    && !edge.orca_two_hop
            })
        {
            continue;
        }
        for (side, edge) in [&path[0], &path[path.len() - 1]].into_iter().enumerate() {
            let first = *ends[side].entry(edge).or_insert(i);
            if first == i {
                continue;
            }
            let branches = [first, i];
            let slots = branches
                .iter()
                .flatten()
                .filter(|&&j| j >= remaining || available.binary_search(&j).is_ok())
                .count();
            if slots > available.len() {
                continue;
            }
            // Keep existing pairs first, then prefer the best-ranked
            // completion. No pairwise path enumeration or extra probes.
            let missing = branches
                .iter()
                .flatten()
                .filter(|&&j| j >= remaining)
                .count();
            let candidate = (missing, i, first);
            if pairs[side].is_none_or(|best| candidate < best) {
                pairs[side] = Some(candidate);
            }
        }
    }
    pairs.sort_unstable();
    let mut reserve = Vec::new();
    for (_, second, first) in pairs.into_iter().flatten() {
        let mut next = reserve.clone();
        for i in [first, second].into_iter().flatten() {
            if !next.contains(&i) && (i >= remaining || available.binary_search(&i).is_ok()) {
                next.push(i);
            }
        }
        if next.len() <= available.len() {
            reserve = next;
        }
    }
    available.retain(|i| !reserve.contains(i));
    for (slot, index) in available
        .into_iter()
        .rev()
        .zip(reserve.into_iter().filter(|&i| i >= remaining))
    {
        rows.swap(slot, index);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(id: &str, protocol: &str, via: Option<&str>) -> Vec<Edge> {
        via.into_iter()
            .chain(["out"])
            .map(|to| Edge {
                pool_id: format!("{id}-{to}"),
                protocol: protocol.into(),
                to: to.into(),
                from_token: None,
                zero_for_one: true,
                orca_two_hop: false,
            })
            .collect()
    }

    #[test]
    fn shared_slots_require_matching_direction_complete_paths_and_replaceable_rows() {
        let execution = SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        };
        let v2 = xone_domain::v2_swap::PROFILE;
        let base = route("base", v2, Some("middle"));
        let mut sibling = route("branch", v2, Some("middle"));
        sibling[0] = base[0].clone();
        let mut wrong_direction = sibling.clone();
        wrong_direction[0].zero_for_one = false;
        let mut mixed = sibling.clone();
        mixed[1].protocol = "uniswap-v3".into();
        let original = vec![
            route("priced", v2, None),
            route("extra", v2, None),
            wrong_direction,
            mixed,
            sibling.clone(),
        ];
        for available in [vec![], vec![1]] {
            let mut rows = original.clone();
            reserve_shared(
                &execution,
                &mut rows,
                2,
                available.clone(),
                Some(&base),
                Vec::as_slice,
                |_| true,
            )
            .unwrap();
            assert_eq!(rows[0], original[0]);
            assert_eq!(rows[1] == sibling, !available.is_empty());
        }
        let mut rows = vec![original[0].clone(), original[1].clone(), base, sibling];
        reserve_shared(
            &execution,
            &mut rows,
            2,
            vec![1],
            None,
            Vec::as_slice,
            |_| true,
        )
        .unwrap();
        assert_eq!(rows[..2], original[..2]);
        reserve_shared(
            &execution,
            &mut rows,
            2,
            vec![0, 1],
            None,
            Vec::as_slice,
            |_| true,
        )
        .unwrap();
        assert_eq!(rows[0][0], rows[1][0]);
    }

    #[test]
    fn stable_and_connected_routes_use_only_replaceable_slots() {
        let mut graph = Graph::default();
        graph.intermediate_degrees.insert("hub".into(), 4);
        graph.intermediate_degrees.insert("out".into(), 10);
        let execution = SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        };
        let fallback = route("gross", "uniswap-v2", None);
        let original = vec![
            route("priced", "uniswap-v2", None),
            route("seed", "uniswap-v2", None),
            route("shard", "uniswap-v2", None),
            route("extra", "uniswap-v2", None),
            route("connected", "uniswap-v2", Some("hub")),
            route("stable", "curve-plain2-basic", None),
        ];
        for slots in [3, 4, 5] {
            let mut rows = original.clone();
            reserve(
                &graph,
                &execution,
                &mut rows,
                slots,
                Some(&fallback),
                |i, _| i < 2,
                Vec::as_slice,
                |row| row != &original[2],
            )
            .unwrap();
            assert_eq!(rows[..3], original[..3]);
            assert_eq!(rows[..slots].contains(&original[5]), slots >= 4);
            assert_eq!(rows[..slots].contains(&original[4]), slots >= 5);
        }
    }

    #[test]
    fn one_spare_slot_can_preserve_both_features_in_either_direction() {
        let mut graph = Graph::default();
        graph.intermediate_degrees.insert("hub".into(), 4);
        let execution = SearchExecution {
            max_pools_per_hop: Some(2),
            control: None,
            funds: None,
        };
        let gross = route("gross", "uniswap-v2", None);
        let stable = route("stable", "velodrome-v2-stable", None);
        let ordinary = route("ordinary", "uniswap-v2", Some("hub"));
        let combined = route("both", "velodrome-v2-stable", Some("hub"));
        for reverse in [false, true] {
            let mut rows = vec![
                (gross.clone(), 0),
                (stable.clone(), 1),
                (ordinary.clone(), 2),
                (combined.clone(), 3),
            ];
            assert!(crate::retain_completed_pools(
                &graph,
                &mut rows,
                &execution,
                reverse,
                |row| &row.0,
                |row| Some(&row.1),
                Ord::cmp,
                |a, b| a.1.cmp(&b.1),
                &crate::gas_ranking::Ranking::default(),
            )
            .unwrap());
            assert_eq!(rows.iter().map(|row| row.1).collect::<Vec<_>>(), [0, 3]);
        }
        let mut final_rows = vec![stable.clone(), ordinary.clone(), combined.clone()];
        reserve(
            &graph,
            &execution,
            &mut final_rows,
            1,
            Some(&gross),
            |_, _| false,
            Vec::as_slice,
            |_| true,
        )
        .unwrap();
        assert_eq!(final_rows[0], combined);
        let mut beam = vec![gross.clone(), stable, ordinary, combined.clone()];
        reserve(
            &graph,
            &execution,
            &mut beam,
            2,
            None,
            |i, _| i == 0,
            Vec::as_slice,
            |_| true,
        )
        .unwrap();
        assert_eq!(&beam[..2], &[gross, combined]);
    }

    #[test]
    fn pool_cap_keeps_the_only_stable_pool_beside_the_best_direct_in_either_direction() {
        let graph = Graph::default();
        let execution = SearchExecution {
            max_pools_per_hop: Some(2),
            control: None,
            funds: None,
        };
        for reverse in [false, true] {
            let mut rows = vec![
                (route("a", "uniswap-v2", None), 0),
                (route("b", "uniswap-v2", None), 1),
                (route("c", "velodrome-v2-stable", None), 2),
            ];
            assert!(crate::retain_completed_pools(
                &graph,
                &mut rows,
                &execution,
                reverse,
                |row| &row.0,
                |row| Some(&row.1),
                Ord::cmp,
                |a, b| a.1.cmp(&b.1),
                &crate::gas_ranking::Ranking::default(),
            )
            .unwrap());
            assert_eq!(rows.iter().map(|row| row.1).collect::<Vec<_>>(), [0, 2]);
        }
    }
}
