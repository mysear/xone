use super::{prefix_step, validated_state, FlowStep, SharedFlowQuote};
use crate::{exact_out::ExactOutAllocation, Allocation};
use num_bigint::BigUint;
use num_traits::{ToPrimitive, Zero};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use xone_domain::{Amount, Pool};
use xone_routing::{evaluate_path, exact_out, Edge, Funds};

pub const CANDIDATE_VERSION: &str = "xone-shared-v2-dag/2";
const BRANCH_EVALUATIONS: usize = 256;
const LARGE_BRANCH_PARTS: usize = 32;

struct Arc<'a> {
    from: &'a str,
    edge: &'a Edge,
    weight: BigUint,
}

#[derive(Default)]
struct Node {
    incoming: Vec<usize>,
    outgoing: Vec<usize>,
    depth: usize,
}

struct Graph<'a> {
    sell: &'a str,
    buy: &'a str,
    arcs: Vec<Arc<'a>>,
    nodes: BTreeMap<&'a str, Node>,
    order: Vec<&'a str>,
}

impl<'a> Graph<'a> {
    fn new(paths: &[(&'a [Edge], &'a [String])], weights: &[&Amount]) -> Option<Self> {
        let (_, first_tokens) = *paths.first()?;
        let sell = first_tokens.first()?.as_str();
        let buy = first_tokens.last()?.as_str();
        let mut arcs: Vec<Arc<'a>> = Vec::new();
        let mut by_pool = BTreeMap::new();
        let mut nodes = BTreeMap::<_, Node>::new();
        let mut merged = false;
        for ((edges, tokens), weight) in paths.iter().zip(weights) {
            for (edge, from) in edges.iter().zip(tokens.iter()) {
                let from = from.as_str();
                if let Some(&index) = by_pool.get(edge.pool_id.as_str()) {
                    let arc: &mut Arc<'_> = arcs.get_mut(index)?;
                    if arc.from != from || arc.edge != edge {
                        return None;
                    }
                    arc.weight += &weight.0;
                    merged = true;
                    continue;
                }
                let index = arcs.len();
                by_pool.insert(edge.pool_id.as_str(), index);
                nodes.entry(from).or_default().outgoing.push(index);
                nodes
                    .entry(edge.to.as_str())
                    .or_default()
                    .incoming
                    .push(index);
                arcs.push(Arc {
                    from,
                    edge,
                    weight: weight.0.clone(),
                });
            }
        }
        // A graph consisting only of a common entrance or exit is already
        // handled by the dedicated execution candidates.
        if !merged
            || !nodes
                .iter()
                .any(|(&token, node)| token != buy && node.incoming.len() > 1)
            || !nodes
                .iter()
                .any(|(&token, node)| token != sell && node.outgoing.len() > 1)
        {
            return None;
        }
        let mut degrees = nodes
            .iter()
            .map(|(&token, node)| (token, node.incoming.len()))
            .collect::<BTreeMap<_, _>>();
        if degrees.get(sell) != Some(&0) || !nodes.get(buy)?.outgoing.is_empty() {
            return None;
        }
        let max_depth = paths.iter().map(|(edges, _)| edges.len()).max()?;
        let mut queue = VecDeque::from([sell]);
        let mut order = Vec::with_capacity(nodes.len());
        while let Some(token) = queue.pop_front() {
            order.push(token);
            let depth = nodes[token].depth + 1;
            for position in 0..nodes[token].outgoing.len() {
                let to = arcs[nodes[token].outgoing[position]].edge.to.as_str();
                let target = nodes.get_mut(to)?;
                target.depth = target.depth.max(depth);
                if target.depth > max_depth {
                    return None;
                }
                let degree = degrees.get_mut(to)?;
                *degree -= 1;
                if *degree == 0 {
                    queue.push_back(to);
                }
            }
        }
        if order.len() != nodes.len() || order.last() != Some(&buy) {
            return None;
        }
        Some(Self {
            sell,
            buy,
            arcs,
            nodes,
            order,
        })
    }

    fn partition<'b>(
        &'b self,
        amount: &'b Amount,
        indexes: &'b [usize],
    ) -> impl Iterator<Item = (usize, BigUint)> + 'b {
        let total: BigUint = indexes.iter().map(|&i| &self.arcs[i].weight).sum();
        let mut cumulative = BigUint::zero();
        let mut assigned = BigUint::zero();
        indexes.iter().map(move |&index| {
            cumulative += &self.arcs[index].weight;
            let next = &amount.0 * &cumulative / &total;
            let share = &next - &assigned;
            assigned = next;
            (index, share)
        })
    }

    fn branch(&self, mut index: usize, reverse: bool) -> (&str, Vec<Edge>) {
        let mut edges = Vec::new();
        loop {
            let arc = &self.arcs[index];
            edges.push(arc.edge.clone());
            let token = if reverse {
                arc.from
            } else {
                arc.edge.to.as_str()
            };
            let node = &self.nodes[token];
            // Internal nodes must have a single producer and consumer.
            // Stop at the first join, fork, or graph endpoint.
            if node.incoming.len() != 1 || node.outgoing.len() != 1 {
                if reverse {
                    edges.reverse();
                }
                return (token, edges);
            }
            index = if reverse {
                node.incoming[0]
            } else {
                node.outgoing[0]
            };
        }
    }

    fn refine_two_branches(
        &self,
        amount: &Amount,
        shares: &mut [(usize, BigUint)],
        state: &BTreeMap<String, Pool>,
        funds: Option<Funds<'_>>,
        remaining: &mut usize,
    ) -> Option<bool> {
        let [(left, left_share), (right, right_share)] = shares else {
            return None;
        };
        let parts = amount
            .0
            .to_usize()
            .filter(|n| *n <= *remaining / 2)
            .unwrap_or_else(|| LARGE_BRANCH_PARTS.min(*remaining / 2));
        if parts < 2 {
            return None;
        }
        let reverse = funds.is_some();
        let (end, left_path) = self.branch(*left, reverse);
        let (other_end, right_path) = self.branch(*right, reverse);
        if end != other_end {
            return None;
        }
        // Only the untouched pools in each isolated branch are needed.
        let branch_state = |path: &[Edge]| {
            path.iter()
                .map(|edge| Some((edge.pool_id.clone(), state.get(&edge.pool_id)?.clone())))
                .collect::<Option<BTreeMap<_, _>>>()
        };
        let left_state = branch_state(&left_path)?;
        let right_state = branch_state(&right_path)?;
        // Include the original split. Small amounts use one part per
        // atom; larger amounts use a bounded grid on the same integer total.
        *remaining -= 2 * parts;
        let replay = |pools: &BTreeMap<_, _>, path: &[Edge], units: BigUint| {
            if units.is_zero() {
                return None;
            }
            let mut pools = pools.clone();
            let amount = Amount::checked(units).ok()?;
            if let Some(funds) = funds {
                let quote = exact_out::evaluate_path(&mut pools, path, &amount, funds).ok()?;
                (quote.amount_out == amount && quote.target_output.is_none())
                    .then_some(quote.amount_in.0)
            } else {
                let output = evaluate_path(&mut pools, path, &amount).ok()?;
                (!output.0.is_zero()).then_some(output.0)
            }
        };
        let mut best: Option<(BigUint, BigUint)> = None;
        let grid = (1..parts)
            .map(|i| &amount.0 * i / parts)
            .filter(|units| units != left_share);
        for units in std::iter::once(left_share.clone()).chain(grid) {
            let (Some(a), Some(b)) = (
                replay(&left_state, &left_path, units.clone()),
                replay(&right_state, &right_path, &amount.0 - &units),
            ) else {
                continue;
            };
            let objective = a + b;
            if best.as_ref().is_none_or(|(_, old)| {
                if reverse {
                    objective < *old
                } else {
                    objective > *old
                }
            }) {
                best = Some((units, objective));
            }
        }
        let (units, _) = best?;
        let changed = *left_share != units;
        *right_share = &amount.0 - &units;
        *left_share = units;
        Some(changed)
    }

    fn finish(
        &self,
        sell_amount: Amount,
        buy_amount: Amount,
        mut by_arc: Vec<Option<FlowStep>>,
    ) -> Option<SharedFlowQuote> {
        let mut steps = Vec::with_capacity(self.arcs.len());
        let mut step_id = vec![0; self.arcs.len()];
        for &token in &self.order {
            let node = &self.nodes[token];
            let dependencies: BTreeSet<_> = node.incoming.iter().map(|&i| step_id[i]).collect();
            for &index in &node.outgoing {
                let mut step = by_arc[index].take()?;
                step.input_from_steps.extend(&dependencies);
                step_id[index] = steps.len();
                steps.push(step);
            }
        }
        Some(SharedFlowQuote {
            sell_amount,
            buy_amount,
            steps,
        })
    }
}

fn select_flow(
    replay: impl Fn(usize, &mut bool) -> Option<SharedFlowQuote>,
    better: impl Fn(&SharedFlowQuote, &SharedFlowQuote) -> bool,
) -> Option<SharedFlowQuote> {
    let mut changed = false;
    let adjusted = replay(BRANCH_EVALUATIONS, &mut changed);
    if !changed {
        return adjusted;
    }
    // Rounding or an execution limit elsewhere in the graph can erase
    // a local gain. Keep the better complete, executable flow.
    let proportional = replay(0, &mut changed);
    match (adjusted, proportional) {
        (Some(adjusted), Some(proportional)) if better(&adjusted, &proportional) => Some(adjusted),
        (adjusted, proportional) => proportional.or(adjusted),
    }
}

pub fn quote_exact_in(pools: &[Pool], allocation: &Allocation) -> Option<SharedFlowQuote> {
    if allocation.routes.len() < 2 || !allocation.refund.0.is_zero() {
        return None;
    }
    let paths = allocation
        .routes
        .iter()
        .map(|route| (route.path.edges.as_slice(), route.path.tokens.as_slice()))
        .collect::<Vec<_>>();
    let weights = allocation
        .routes
        .iter()
        .map(|route| &route.amount_in)
        .collect::<Vec<_>>();
    if weights.iter().any(|weight| weight.0.is_zero()) {
        return None;
    }
    let graph = Graph::new(&paths, &weights)?;
    select_flow(
        |budget, changed| {
            replay_exact_in(
                &graph,
                validated_state(pools, &paths)?,
                allocation,
                budget,
                changed,
            )
        },
        |a, b| a.buy_amount > b.buy_amount,
    )
}

fn replay_exact_in(
    graph: &Graph<'_>,
    mut state: BTreeMap<String, Pool>,
    allocation: &Allocation,
    mut budget: usize,
    changed: &mut bool,
) -> Option<SharedFlowQuote> {
    let mut steps = (0..graph.arcs.len()).map(|_| None).collect::<Vec<_>>();
    let mut balances = BTreeMap::from([(graph.sell, allocation.sell_amount.0.clone())]);
    for &token in &graph.order[..graph.order.len() - 1] {
        let input = Amount::checked(balances.remove(token)?).ok()?;
        let mut shares: Vec<_> = graph
            .partition(&input, &graph.nodes[token].outgoing)
            .collect();
        *changed |= graph
            .refine_two_branches(&input, &mut shares, &state, None, &mut budget)
            .unwrap_or(false);
        for (index, share) in shares {
            let edge = graph.arcs[index].edge;
            let edges = std::slice::from_ref(edge);
            let share = Amount::checked(share).ok()?;
            let output = evaluate_path(&mut state, edges, &share).ok()?;
            if share.0.is_zero() || output.0.is_zero() {
                return None;
            }
            *balances.entry(edge.to.as_str()).or_default() += &output.0;
            steps[index] = Some(prefix_step(edges, share, output));
        }
    }
    let output = Amount::checked(balances.remove(graph.buy)?).ok()?;
    graph.finish(allocation.sell_amount.clone(), output, steps)
}

pub fn quote_exact_out(
    pools: &[Pool],
    allocation: &ExactOutAllocation,
    funds: Funds<'_>,
) -> Option<SharedFlowQuote> {
    if allocation.routes.len() < 2
        || allocation.gross_buy_amount.is_some()
        || allocation
            .routes
            .iter()
            .any(|route| route.target_output.is_some())
    {
        return None;
    }
    let paths = allocation
        .routes
        .iter()
        .map(|route| (route.edges.as_slice(), route.tokens.as_slice()))
        .collect::<Vec<_>>();
    let weights = allocation
        .routes
        .iter()
        .map(|route| &route.amount_out)
        .collect::<Vec<_>>();
    if weights.iter().any(|weight| weight.0.is_zero()) {
        return None;
    }
    let graph = Graph::new(&paths, &weights)?;
    select_flow(
        |budget, changed| {
            replay_exact_out(
                &graph,
                validated_state(pools, &paths)?,
                allocation,
                funds,
                budget,
                changed,
            )
        },
        |a, b| a.sell_amount < b.sell_amount,
    )
}

fn replay_exact_out(
    graph: &Graph<'_>,
    mut state: BTreeMap<String, Pool>,
    allocation: &ExactOutAllocation,
    funds: Funds<'_>,
    mut budget: usize,
    changed: &mut bool,
) -> Option<SharedFlowQuote> {
    let mut steps = (0..graph.arcs.len()).map(|_| None).collect::<Vec<_>>();
    let mut demand = BTreeMap::from([(graph.buy, allocation.target_output.0.clone())]);
    for &token in graph.order[1..].iter().rev() {
        let wanted = Amount::checked(demand.remove(token)?).ok()?;
        let mut shares: Vec<_> = graph
            .partition(&wanted, &graph.nodes[token].incoming)
            .collect();
        *changed |= graph
            .refine_two_branches(&wanted, &mut shares, &state, Some(funds), &mut budget)
            .unwrap_or(false);
        for (index, share) in shares {
            let arc = &graph.arcs[index];
            let edges = std::slice::from_ref(arc.edge);
            let output = Amount::checked(share).ok()?;
            let quote = exact_out::evaluate_path(&mut state, edges, &output, funds).ok()?;
            if output.0.is_zero() || quote.amount_out != output || quote.target_output.is_some() {
                return None;
            }
            *demand.entry(arc.from).or_default() += &quote.amount_in.0;
            steps[index] = Some(prefix_step(edges, quote.amount_in, output));
        }
    }
    let input = Amount::checked(demand.remove(graph.sell)?).ok()?;
    if input.0 > allocation.input_budget.0 {
        return None;
    }
    graph.finish(input, allocation.target_output.clone(), steps)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(tokens: &[&str]) -> (Vec<Edge>, Vec<String>) {
        let edges = tokens
            .windows(2)
            .map(|pair| Edge {
                pool_id: format!("{}-{}", pair[0], pair[1]),
                protocol: "uniswap-v2-complete".into(),
                zero_for_one: true,
                from_token: None,
                to: pair[1].into(),
            })
            .collect();
        (edges, tokens.iter().map(|token| (*token).into()).collect())
    }

    fn admitted(first: &[&str], second: &[&str]) -> bool {
        let paths = [path(first), path(second)];
        let paths = paths
            .iter()
            .map(|(edges, tokens)| (edges.as_slice(), tokens.as_slice()))
            .collect::<Vec<_>>();
        let amount: Amount = "100".parse().unwrap();
        Graph::new(&paths, &[&amount, &amount]).is_some()
    }

    #[test]
    fn shared_dag_requires_acyclic_paths_within_the_basis_hop_limit() {
        assert!(admitted(&["a", "b", "d", "e"], &["a", "b", "c", "d", "e"]));
        assert!(!admitted(
            &["a", "b", "c", "d", "e"],
            &["a", "b", "d", "c", "e"],
        ));
        assert!(!admitted(
            &["a", "b", "d", "e", "g"],
            &["a", "b", "c", "d", "g"],
        ));
    }

    #[test]
    fn refinement_keeps_a_better_or_only_feasible_proportional_flow() {
        for (adjusted, expected) in [(Some(9), 10), (None, 10), (Some(11), 11)] {
            let selected = select_flow(
                |budget, changed| {
                    let buy = if budget == 0 {
                        10
                    } else {
                        *changed = true;
                        adjusted?
                    };
                    Some(SharedFlowQuote {
                        sell_amount: "12".parse().unwrap(),
                        buy_amount: buy.to_string().parse().unwrap(),
                        steps: Vec::new(),
                    })
                },
                |a, b| a.buy_amount > b.buy_amount,
            )
            .unwrap();
            assert_eq!(selected.buy_amount.to_string(), expected.to_string());
        }
    }
}
