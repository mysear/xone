use super::{preferred_flow, prefix_step, split, validated_state, FlowStep, SearchStats, SharedFlowQuote};
use crate::reserve_curve_bound::{equal_marginal_split, Curve, Quantity};
use crate::{exact_out::ExactOutAllocation, Allocation};
use num_bigint::BigUint;
use num_traits::Zero;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use xone_domain::{Amount, Pool};
use xone_routing::{evaluate_path, exact_out, Edge, Funds};

pub const CANDIDATE_VERSION: &str = "xone-shared-v2-dag/7";
pub const MAX_INTEGER_FLOW_ATOMS: usize = 32;
pub const MAX_INTEGER_FLOW_REPLAYS: usize = 64;
pub const MAX_REFINEMENT_REPLAYS: usize = 32;
pub const REFINEMENT_POLICY: &str = "CURVE_SEEDED_ROUND_ROBIN_ADAPTIVE_INTEGER_TRANSFERS";

struct CurveSeed {
    arcs: [usize; 2],
    curves: [Curve; 2],
    height: usize,
}

// In series the continuous V2 maps compose exactly. In parallel, add
// effective reserves (B/C, A/C). This is exact for equal spot rates and
// only a search hint otherwise, never a bound or a settlement amount.
fn series(first: Curve, second: Curve) -> Curve {
    Curve {
        curvature: first.curvature * &second.input + second.curvature * &first.output,
        input: first.input * second.input,
        output: first.output * second.output,
    }
}

fn parallel(a: &Curve, b: &Curve) -> Curve {
    Curve {
        input: &a.input * &b.curvature + &b.input * &a.curvature,
        output: &a.output * &b.curvature + &b.output * &a.curvature,
        curvature: &a.curvature * &b.curvature,
    }
}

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
        if !merged {
            return None;
        }
        let forks = nodes
            .values()
            .filter(|node| node.outgoing.len() > 1)
            .count();
        let joins = nodes
            .values()
            .filter(|node| node.incoming.len() > 1)
            .count();
        // A single split and merge touching an endpoint belongs to the
        // dedicated prefix or suffix candidate. With multiple split or
        // merge sites, some routes can bypass a shared segment entirely.
        if forks == 0
            || (forks == 1
                && joins == 1
                && (nodes.get(sell)?.outgoing.len() > 1 || nodes.get(buy)?.incoming.len() > 1))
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
        weights: Option<&'b [BigUint]>,
    ) -> impl Iterator<Item = (usize, BigUint)> + 'b {
        let weight = move |index: usize| weights.map_or(&self.arcs[index].weight, |w| &w[index]);
        let total: BigUint = indexes.iter().map(|&i| weight(i)).sum();
        let mut cumulative = BigUint::zero();
        let mut assigned = BigUint::zero();
        indexes.iter().map(move |&index| {
            cumulative += weight(index);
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

    // Collapse isolated binary subtrees only up to their first join.
    // A second producer would make the local amount depend on another
    // branch, so never include any common suffix twice.
    fn branch_model(
        &self,
        index: usize,
        reverse: bool,
        state: &BTreeMap<String, Pool>,
        can_continue: &impl Fn() -> bool,
        seeds: &mut Vec<CurveSeed>,
    ) -> Option<(&str, Curve, usize)> {
        if !can_continue() {
            return None;
        }
        let (end, path) = self.branch(index, reverse);
        let stem = split::branch_curve(state, &path)?;
        let node = &self.nodes[end];
        let (sources, targets) = if reverse {
            (&node.outgoing, &node.incoming)
        } else {
            (&node.incoming, &node.outgoing)
        };
        if sources.len() != 1 {
            return Some((end, stem, 0));
        }
        let [a, b] = targets.as_slice() else {
            return None;
        };
        let (join, seed) = self.curve_seed([*a, *b], reverse, state, can_continue, seeds)?;
        let combined = parallel(&seed.curves[0], &seed.curves[1]);
        let model = if reverse {
            series(combined, stem)
        } else {
            series(stem, combined)
        };
        let height = seed.height;
        seeds.push(seed);
        Some((join, model, height))
    }

    fn curve_seed(
        &self,
        [a, b]: [usize; 2],
        reverse: bool,
        state: &BTreeMap<String, Pool>,
        can_continue: &impl Fn() -> bool,
        seeds: &mut Vec<CurveSeed>,
    ) -> Option<(&str, CurveSeed)> {
        let (left_end, left, l_height) = self.branch_model(a, reverse, state, can_continue, seeds)?;
        let (right_end, right, r_height) = self.branch_model(b, reverse, state, can_continue, seeds)?;
        (left_end == right_end).then_some((left_end, CurveSeed {
            arcs: [a, b],
            curves: [left, right],
            height: 1 + l_height.max(r_height),
        }))
    }

    // Return only a binary fork whose branches did not immediately
    // rejoin. Ordinary branches already use split::refine below.
    fn refine_branches(
        &self,
        amount: &Amount,
        shares: &mut [(usize, BigUint)],
        state: &BTreeMap<String, Pool>,
        funds: Option<Funds<'_>>,
        stats: &mut SearchStats,
        can_continue: &impl Fn() -> bool,
    ) -> Option<[usize; 2]> {
        if shares.len() < 2 {
            return None;
        }
        let branches = shares
            .iter()
            .map(|(index, _)| self.branch(*index, funds.is_some()))
            .collect::<Vec<_>>();
        let (join, _) = branches.first()?;
        if branches.iter().any(|(end, _)| end != join) {
            return (shares.len() == 2).then(|| [shares[0].0, shares[1].0]);
        }
        let paths = branches
            .iter()
            .map(|(_, path)| path.as_slice())
            .collect::<Vec<_>>();
        let original = shares
            .iter()
            .map(|(_, units)| units.clone())
            .collect::<Vec<_>>();
        let units = split::refine(
            &amount.0,
            &original,
            &paths,
            state,
            funds,
            stats,
            can_continue,
        )?;
        for ((_, share), units) in shares.iter_mut().zip(units) {
            *share = units;
        }
        None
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

type FlowPartition<'a> =
    dyn FnMut(&Amount, &[usize], &BTreeMap<String, Pool>) -> Option<Vec<(usize, BigUint)>> + 'a;

fn replay_committed(
    graph: &Graph<'_>,
    candidate: &SharedFlowQuote,
    exact_out: bool,
    replay: impl Fn(&mut FlowPartition<'_>) -> Option<SharedFlowQuote>,
) -> Option<SharedFlowQuote> {
    if candidate.steps.len() != graph.arcs.len() {
        return None;
    }
    let mut amounts = vec![&candidate.sell_amount.0; graph.arcs.len()];
    let indexes = graph.order.iter().flat_map(|token| &graph.nodes[token].outgoing);
    for (&index, step) in indexes.zip(&candidate.steps) {
        amounts[index] = if exact_out { &step.amount_out.0 } else { &step.amount_in.0 };
    }
    replay(&mut |quantity, arcs, _| {
        if arcs.iter().map(|&index| amounts[index]).sum::<BigUint>() != quantity.0 {
            return None;
        }
        Some(arcs.iter().map(|&index| (index, amounts[index].clone())).collect())
    }).filter(|result| result == candidate)
}

fn optimize_flow(
    graph: &Graph<'_>,
    amount: &Amount,
    funds: Option<Funds<'_>>,
    stats: &mut SearchStats,
    can_continue: &impl Fn() -> bool,
    replay: impl Fn(&mut FlowPartition<'_>) -> Option<SharedFlowQuote>,
) -> Option<SharedFlowQuote> {
    let exact_out = funds.is_some();
    // Store a complete replay before optional work can spend the deadline.
    let baseline = replay(&mut |quantity, arcs, _| {
        Some(graph.partition(quantity, arcs, None).collect())
    });
    let (best, exhaustive) =
        enumerate_integer_flows(amount, baseline, exact_out, stats, can_continue, &replay);
    if exhaustive || !can_continue() {
        return best;
    }
    let mut seeds = Vec::<CurveSeed>::new();
    let pair_count = graph.nodes.values().map(|node| {
        let arcs = if exact_out { &node.incoming } else { &node.outgoing };
        arcs.len() * arcs.len().saturating_sub(1) / 2
    }).sum::<usize>();
    let model_nested = (2..=MAX_REFINEMENT_REPLAYS / 8).contains(&pair_count);
    let adjusted = replay(&mut |quantity, arcs, pools| {
        let mut shares: Vec<_> = graph.partition(quantity, arcs, None).collect();
        let fork = graph.refine_branches(quantity, &mut shares, pools, funds, stats, can_continue);
        if let Some(pair) = fork.filter(|pair| model_nested && !seeds.iter().any(|s| s.arcs == *pair)) {
            // Collect descendants once, discarding partial trees on failure.
            let mut children = Vec::new();
            if let Some((_, root)) = graph.curve_seed(pair, exact_out, pools, can_continue, &mut children) {
                seeds.push(root);
                seeds.extend(children.into_iter().rev());
            }
        }
        Some(shares)
    });
    // A local gain still has to improve the full flow after integer
    // settlement and execution limits at the other nodes.
    let best = preferred_flow(best, adjusted, exact_out);
    refine_flow(graph, best, exact_out, &seeds, stats, can_continue, |weights| {
        replay(&mut |quantity, arcs, _| {
            Some(graph.partition(quantity, arcs, Some(weights)).collect())
        })
    })
}

// The balances at later decision nodes depend on earlier choices. Replay
// each decision prefix and enumerate partitions of the actual local amount.
fn enumerate_integer_flows(
    amount: &Amount,
    mut best: Option<SharedFlowQuote>,
    exact_out: bool,
    stats: &mut SearchStats,
    can_continue: &impl Fn() -> bool,
    replay: impl Fn(&mut FlowPartition<'_>) -> Option<SharedFlowQuote>,
) -> (Option<SharedFlowQuote>, bool) {
    if amount.0 > BigUint::from(MAX_INTEGER_FLOW_ATOMS) {
        return (best, false);
    }
    let mut pending = vec![Vec::<Vec<BigUint>>::new()];
    for remaining in (0..MAX_INTEGER_FLOW_REPLAYS).rev() {
        if !can_continue() {
            return (best, false);
        }
        let Some(prefix) = pending.pop() else {
            break;
        };
        let mut choices = prefix.iter();
        let mut missing = None;
        stats.integer_replays += 1;
        let candidate = replay(&mut |quantity, arcs, _| {
            if let [arc] = arcs {
                return Some(vec![(*arc, quantity.0.clone())]);
            }
            if let Some(shares) = choices.next() {
                return Some(arcs.iter().copied().zip(shares.iter().cloned()).collect());
            }
            missing = Some((quantity.0.clone(), arcs.len()));
            None
        });
        if let Some((quantity, branches)) = missing {
            let capacity = remaining.saturating_sub(pending.len());
            let Some(splits) = split::exhaustive_splits(&quantity, branches, capacity) else {
                stats.integer_truncated = true;
                continue;
            };
            for shares in splits.into_iter().rev() {
                let mut next = prefix.clone();
                next.push(shares);
                pending.push(next);
            }
        } else {
            best = preferred_flow(best, candidate, exact_out);
        }
    }
    stats.integer_truncated |= !pending.is_empty();
    (best, !stats.integer_truncated && can_continue())
}

// Reprice the entire graph after transferring amounts between incident arcs.
// Other nodes retain their incumbent proportions as amounts change.
// Visit one pair per decision site before considering a second pair at
// any site. At a wide split try nearby branches around the ring first,
// so the first branch does not monopolize every comparison.
fn refinement_pairs(graph: &Graph<'_>, exact_out: bool) -> Vec<(usize, usize)> {
    let mut sites = Vec::new();
    for token in &graph.order {
        let node = &graph.nodes[token];
        let arcs = if exact_out {
            &node.incoming
        } else {
            &node.outgoing
        };
        let n = arcs.len();
        if n < 2 {
            continue;
        }
        let pairs = (1..=n / 2).flat_map(move |distance| {
            let count = if distance * 2 == n { n / 2 } else { n };
            (0..count).map(move |i| (arcs[i], arcs[(i + distance) % n]))
        });
        sites.push(pairs);
    }
    let mut pairs = Vec::new();
    while !sites.is_empty() {
        sites.retain_mut(|site| match site.next() {
            Some(pair) => {
                pairs.push(pair);
                true
            }
            None => false,
        });
    }
    pairs
}

fn refine_flow(
    graph: &Graph<'_>,
    incumbent: Option<SharedFlowQuote>,
    exact_out: bool,
    seeds: &[CurveSeed],
    stats: &mut SearchStats,
    can_continue: &impl Fn() -> bool,
    replay: impl Fn(&[BigUint]) -> Option<SharedFlowQuote>,
) -> Option<SharedFlowQuote> {
    // The ordered split provides seed proportions even when the first merged
    // replay fails on integer settlement or the ExactOut input cap.
    let mut weights = graph
        .arcs
        .iter()
        .map(|arc| arc.weight.clone())
        .collect::<Vec<_>>();
    let settle = |weights: &mut [BigUint], flow: &SharedFlowQuote| {
        let indexes = graph
            .order
            .iter()
            .flat_map(|token| &graph.nodes[token].outgoing);
        for (&index, step) in indexes.zip(&flow.steps) {
            weights[index] = if exact_out {
                &step.amount_out
            } else {
                &step.amount_in
            }
            .0
            .clone();
        }
    };
    if let Some(flow) = &incumbent {
        settle(&mut weights, flow);
    }

    let atom = BigUint::from(1u8);
    let mut best = incumbent;
    let pairs = refinement_pairs(graph, exact_out);
    let mut steps = vec![[None::<BigUint>, None]; pairs.len()];
    let mut attempted = BTreeSet::from([weights.clone()]);
    let mut assess = |proposal: Vec<BigUint>, best: &mut Option<SharedFlowQuote>| {
        if !attempted.insert(proposal.clone()) {
            return Some(false);
        }
        // Only a new, positive transfer consumes a slot. Finishing
        // exactly at the cap is not by itself proof of skipped work.
        if stats.refinement_replays == MAX_REFINEMENT_REPLAYS {
            stats.refinement_truncated = true;
            return None;
        }
        stats.refinement_replays += 1;
        if let Some(candidate) = replay(&proposal) {
            if best
                .as_ref()
                .is_none_or(|current| candidate.improves_on(current, exact_out))
            {
                *best = Some(candidate);
                return Some(true);
            }
        }
        Some(false)
    };
    // Spend at most half of the same replay budget near nested curve
    // crossings. Keep two full bidirectional sweeps for adaptive search
    // and leave the original recovery sequence intact for infeasible seeds.
    if best.is_some() && !seeds.is_empty() {
        let quantity = if exact_out { Quantity::Output } else { Quantity::Input };
        // One pair per site, then divide remaining pairs by subtree
        // height. Rounding at ancestors propagates through more swaps.
        let extra = MAX_REFINEMENT_REPLAYS / 4 - seeds.len();
        let total_height = seeds.iter().map(|s| s.height).sum::<usize>();
        let mut height = 0;
        let mut given = 0;
        // Visit in settlement order so later splits use their actual
        // new balances, including integer rounding along the stem.
        for seed in seeds {
            height += seed.height;
            let prefix = (extra * height).div_ceil(total_height);
            let radius = 1 + prefix - given;
            given = prefix;
            let [left, right] = seed.arcs;
            let total = &weights[left] + &weights[right];
            let Some((center, _)) = equal_marginal_split(
                &seed.curves[0], &seed.curves[1], &total, quantity, can_continue,
            ) else {
                continue;
            };
            for distance in 0..radius {
                for share in [
                    (center > BigUint::from(distance)).then(|| &center - distance),
                    Some(&center + distance + 1usize),
                ].into_iter().flatten() {
                    if !can_continue() {
                        return best;
                    }
                    if share.is_zero() || share >= total {
                        continue;
                    }
                    let mut proposal = weights.clone();
                    proposal[right] = &total - &share;
                    proposal[left] = share;
                    if assess(proposal, &mut best).is_none() {
                        return best;
                    }
                }
            }
            if let Some(flow) = &best {
                settle(&mut weights, flow);
            }
        }
    }
    // Preserve single-atom probes when a full coarse sweep still fits.
    let coarse_round = usize::from(pairs.len() <= MAX_REFINEMENT_REPLAYS / 4);
    for round in 0.. {
        let probe_atom = round < coarse_round;
        // Try extreme proportions if neither seed nor coarse transfers
        // have settled within the input cap.
        let probe_boundary = round == coarse_round + 1 && best.is_none();
        let mut active = false;
        for (&(left, right), directions) in pairs.iter().zip(&mut steps) {
            let mut improved = false;
            for ((donor, receiver), step) in [(left, right), (right, left)]
                .into_iter()
                .zip(directions.iter_mut())
            {
                if !can_continue() {
                    return best;
                }
                if weights[donor] <= atom {
                    continue;
                }
                let transferable = &weights[donor] - &atom;
                let delta = if probe_atom {
                    atom.clone()
                } else if probe_boundary {
                    transferable
                } else if let Some(size) = step.as_ref() {
                    size.min(&transferable).clone()
                } else {
                    (transferable / 2u8).max(atom.clone())
                };
                // Track even duplicate proposals: their interval still
                // has to shrink on the next sweep.
                if !probe_atom && !probe_boundary {
                    active |= delta > atom;
                    *step = Some(delta.clone());
                }
                let mut proposal = weights.clone();
                proposal[donor] -= &delta;
                proposal[receiver] += &delta;
                let Some(gain) = assess(proposal, &mut best) else {
                    return best;
                };
                improved |= gain;
            }
            // Compare both directions at the same center. Rebase on the
            // actual settled shares, as an upstream move can change a
            // downstream node's total and the value of one local atom.
            if let (true, Some(flow)) = (improved, &best) {
                settle(&mut weights, flow);
                active = true;
            }
            if !probe_atom && !probe_boundary {
                // A losing half-step must still probe an eighth of each
                // donor's own transferable amount, even on a skewed split.
                let divisor = if improved { 2u8 } else { 4u8 };
                for size in directions.iter_mut().flatten() {
                    *size = (&*size / divisor).max(atom.clone());
                }
            }
        }
        // A half-step can already be one atom while the boundary is
        // farther away. Keep that recovery probe for an infeasible seed.
        let boundary_pending = round == coarse_round && best.is_none();
        if !probe_atom && !probe_boundary && !boundary_pending && !active {
            break;
        }
    }
    best
}

pub fn quote_exact_in(pools: &[Pool], allocation: &Allocation) -> Option<SharedFlowQuote> {
    quote_exact_in_with_budget(pools, allocation, &|| true)
}

pub fn quote_exact_in_with_budget(
    pools: &[Pool],
    allocation: &Allocation,
    can_continue: &impl Fn() -> bool,
) -> Option<SharedFlowQuote> {
    quote_exact_in_with_stats(pools, allocation, can_continue).0
}

pub fn quote_exact_in_with_stats(
    pools: &[Pool],
    allocation: &Allocation,
    can_continue: &impl Fn() -> bool,
) -> (Option<SharedFlowQuote>, SearchStats) {
    let mut stats = SearchStats::default();
    let quote = exact_in_flow(pools, allocation, can_continue, None, &mut stats);
    (quote, stats)
}

pub fn replay_candidate_exact_in(
    pools: &[Pool], allocation: &Allocation, candidate: &SharedFlowQuote,
) -> Option<SharedFlowQuote> {
    exact_in_flow(pools, allocation, &|| true, Some(candidate), &mut SearchStats::default())
}

fn exact_in_flow(
    pools: &[Pool],
    allocation: &Allocation,
    can_continue: &impl Fn() -> bool,
    candidate: Option<&SharedFlowQuote>,
    stats: &mut SearchStats,
) -> Option<SharedFlowQuote> {
    if !can_continue() {
        return None;
    }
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
    let state = validated_state(pools, &paths)?;
    let replay = |partition: &mut FlowPartition<'_>| {
        replay_exact_in(&graph, state.clone(), allocation, partition, can_continue)
    };
    if let Some(candidate) = candidate {
        return replay_committed(&graph, candidate, false, replay);
    }
    optimize_flow(
        &graph,
        &allocation.sell_amount,
        None,
        stats,
        can_continue,
        replay,
    )
}

fn replay_exact_in(
    graph: &Graph<'_>,
    mut state: BTreeMap<String, Pool>,
    allocation: &Allocation,
    partition: &mut FlowPartition<'_>,
    can_continue: &impl Fn() -> bool,
) -> Option<SharedFlowQuote> {
    let mut steps = (0..graph.arcs.len()).map(|_| None).collect::<Vec<_>>();
    let mut balances = BTreeMap::from([(graph.sell, allocation.sell_amount.0.clone())]);
    for &token in &graph.order[..graph.order.len() - 1] {
        let input = Amount::checked(balances.remove(token)?).ok()?;
        let shares = partition(&input, &graph.nodes[token].outgoing, &state)?;
        if !can_continue() {
            return None;
        }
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
    quote_exact_out_with_budget(pools, allocation, funds, &|| true)
}

pub fn quote_exact_out_with_budget(
    pools: &[Pool],
    allocation: &ExactOutAllocation,
    funds: Funds<'_>,
    can_continue: &impl Fn() -> bool,
) -> Option<SharedFlowQuote> {
    quote_exact_out_with_stats(pools, allocation, funds, can_continue).0
}

pub fn quote_exact_out_with_stats(
    pools: &[Pool],
    allocation: &ExactOutAllocation,
    funds: Funds<'_>,
    can_continue: &impl Fn() -> bool,
) -> (Option<SharedFlowQuote>, SearchStats) {
    let mut stats = SearchStats::default();
    let quote = exact_out_flow(pools, allocation, funds, can_continue, None, &mut stats);
    (quote, stats)
}

pub fn replay_candidate_exact_out(
    pools: &[Pool], allocation: &ExactOutAllocation, funds: Funds<'_>, candidate: &SharedFlowQuote,
) -> Option<SharedFlowQuote> {
    exact_out_flow(pools, allocation, funds, &|| true, Some(candidate), &mut SearchStats::default())
}

fn exact_out_flow(
    pools: &[Pool],
    allocation: &ExactOutAllocation,
    funds: Funds<'_>,
    can_continue: &impl Fn() -> bool,
    candidate: Option<&SharedFlowQuote>,
    stats: &mut SearchStats,
) -> Option<SharedFlowQuote> {
    if !can_continue() {
        return None;
    }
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
    let state = validated_state(pools, &paths)?;
    let replay = |partition: &mut FlowPartition<'_>| {
        replay_exact_out(&graph, state.clone(), allocation, funds, partition, can_continue)
    };
    if let Some(candidate) = candidate {
        return replay_committed(&graph, candidate, true, replay);
    }
    optimize_flow(
        &graph,
        &allocation.target_output,
        Some(funds),
        stats,
        can_continue,
        replay,
    )
}

fn replay_exact_out(
    graph: &Graph<'_>,
    mut state: BTreeMap<String, Pool>,
    allocation: &ExactOutAllocation,
    funds: Funds<'_>,
    partition: &mut FlowPartition<'_>,
    can_continue: &impl Fn() -> bool,
) -> Option<SharedFlowQuote> {
    let mut steps = (0..graph.arcs.len()).map(|_| None).collect::<Vec<_>>();
    let mut demand = BTreeMap::from([(graph.buy, allocation.target_output.0.clone())]);
    for &token in graph.order[1..].iter().rev() {
        let wanted = Amount::checked(demand.remove(token)?).ok()?;
        let shares = partition(&wanted, &graph.nodes[token].incoming, &state)?;
        if !can_continue() {
            return None;
        }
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
                orca_two_hop: false,
                pool_id: format!("{}-{}", pair[0], pair[1]),
                protocol: "uniswap-v2-complete".into(),
                zero_for_one: true,
                from_token: None,
                to: pair[1].into(),
            })
            .collect();
        (edges, tokens.iter().map(|token| (*token).into()).collect())
    }

    fn admitted_paths(routes: &[&[&str]]) -> bool {
        let paths = routes.iter().map(|tokens| path(tokens)).collect::<Vec<_>>();
        let paths = paths
            .iter()
            .map(|(edges, tokens)| (edges.as_slice(), tokens.as_slice()))
            .collect::<Vec<_>>();
        let amount: Amount = "100".parse().unwrap();
        Graph::new(&paths, &vec![&amount; paths.len()]).is_some()
    }

    fn admitted(first: &[&str], second: &[&str]) -> bool {
        admitted_paths(&[first, second])
    }

    #[test]
    fn shared_dag_admits_partial_prefix_and_suffix_groups() {
        let prefix = [
            &["a", "b", "z"][..],
            &["a", "b", "c", "z"],
            &["a", "d", "z"],
        ];
        let suffix = [
            &["a", "b", "z"][..],
            &["a", "c", "b", "z"],
            &["a", "d", "z"],
        ];
        assert!(!admitted_paths(&prefix[..2]));
        assert!(!admitted_paths(&suffix[..2]));
        assert!(admitted_paths(&prefix));
        assert!(admitted_paths(&suffix));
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
    fn wide_decision_sites_share_the_first_sweep_in_both_directions() {
        // Six independent branches at A and a pair behind a common A-B
        // segment. The original donor-major traversal spent 32 replays at
        // A alone. In reverse, Z is also a wide decision site.
        let routes = ["c", "d", "e", "f", "g", "h"]
            .map(|via| path(&["a", via, "z"]));
        let nested = [path(&["a", "b", "i", "k", "z"]), path(&["a", "b", "j", "k", "z"])];
        let paths = routes
            .iter()
            .chain(&nested)
            .map(|(edges, tokens)| (edges.as_slice(), tokens.as_slice()))
            .collect::<Vec<_>>();
        let amount: Amount = "100".parse().unwrap();
        let graph = Graph::new(&paths, &vec![&amount; paths.len()]).unwrap();
        for (exact_out, site) in [
            (false, &graph.nodes["b"].outgoing),
            (true, &graph.nodes["k"].incoming),
        ] {
            let pairs = refinement_pairs(&graph, exact_out);
            assert!(pairs[..2].contains(&(site[0], site[1])));
            let distinct = pairs
                .iter()
                .map(|&(a, b)| (a.min(b), a.max(b)))
                .collect::<BTreeSet<_>>();
            assert_eq!(distinct.len(), 7 * 6 / 2 + 1);
            assert_eq!(pairs.len(), distinct.len());
            let replays = std::cell::Cell::new(0);
            let mut stats = SearchStats::default();
            let selected = refine_flow(&graph, None, exact_out, &[], &mut stats, &|| true, |weights| {
                replays.set(replays.get() + 1);
                assert!(weights.iter().all(|w| !w.is_zero()));
                None
            });
            assert!(selected.is_none());
            assert_eq!(replays.get(), MAX_REFINEMENT_REPLAYS);
            assert_eq!(stats.refinement_replays, replays.get());
            assert!(stats.refinement_truncated);
        }
    }

    #[test]
    fn keeps_first_feasible_exact_out_after_rejected_seed_and_cancellation() {
        let first = path(&["a", "b", "d", "e"]);
        let second = path(&["a", "b", "c", "d", "e"]);
        let amount: Amount = "100".parse().unwrap();
        let graph = Graph::new(
            &[(&first.0, &first.1), (&second.0, &second.1)],
            &[&amount, &amount],
        )
        .unwrap();
        let expired = std::cell::Cell::new(false);
        let first_arc = graph.nodes["d"].incoming[0];
        let feasible = SharedFlowQuote {
            sell_amount: "150".parse().unwrap(),
            buy_amount: "200".parse().unwrap(),
            steps: Vec::new(),
        };
        let mut stats = SearchStats::default();
        let selected = refine_flow(&graph, None, true, &[], &mut stats, &|| !expired.get(), |weights| {
            assert!(!expired.get());
            if weights[first_arc] > BigUint::from(60u8) {
                return None;
            }
            expired.set(true);
            Some(feasible.clone())
        });
        assert_eq!(selected, Some(feasible));
        assert!(stats.refinement_replays > 0 && !stats.refinement_truncated);
    }

    #[test]
    fn keeps_the_verified_proportional_flow_if_branch_refinement_times_out() {
        use std::cell::Cell;

        let first = path(&["a", "b", "d", "e"]);
        let second = path(&["a", "b", "c", "d", "e"]);
        let amount: Amount = "100".parse().unwrap();
        let graph = Graph::new(
            &[(&first.0, &first.1), (&second.0, &second.1)],
            &[&amount, &amount],
        ).unwrap();
        let state = BTreeMap::new();
        let funds = Funds { sender: "a", recipient: "e" };
        for (funds, decision) in [
            (None, &graph.nodes["b"].outgoing),
            (Some(funds), &graph.nodes["d"].incoming),
        ] {
            let partitioning = Cell::new(false);
            let expired = Cell::new(false);
            let can_continue = || {
                // Only optional branch work checks the clock while this
                // replay callback is partitioning the node.
                expired.set(expired.get() || partitioning.get());
                !expired.get()
            };
            let baseline = SharedFlowQuote {
                sell_amount: amount.clone(),
                buy_amount: amount.clone(),
                steps: Vec::new(),
            };
            let mut stats = SearchStats::default();
            let selected = optimize_flow(&graph, &amount, funds, &mut stats, &can_continue, |partition| {
                partitioning.set(true);
                let shares = partition(&amount, decision, &state);
                partitioning.set(false);
                let shares = shares?;
                assert_eq!(shares.len(), 2);
                let assigned = shares.into_iter().map(|(_, quantity)| quantity).sum::<BigUint>();
                assert_eq!(assigned, amount.0);
                can_continue().then(|| baseline.clone())
            });
            assert!(expired.get());
            assert_eq!(selected, Some(baseline));
            assert_eq!(stats, SearchStats::default());
        }
    }

    #[test]
    fn integer_flow_search_combines_decisions_with_changing_local_totals() {
        use num_traits::ToPrimitive;
        use std::cell::RefCell;

        let amount: Amount = "5".parse().unwrap();
        for exact_out in [false, true] {
            let examined = RefCell::new(BTreeSet::new());
            let mut stats = SearchStats::default();
            let (best, complete) = enumerate_integer_flows(&amount, None, exact_out, &mut stats, &|| true, |split| {
                let state = BTreeMap::new();
                let first = split(&amount, &[0, 1], &state)?;
                let first_share = first[0].1.to_u32()?;
                let local_total = Amount(&first[0].1 + 3u8);
                let second = split(&local_total, &[2, 3], &state)?;
                assert_eq!(&second[0].1 + &second[1].1, local_total.0);
                let second_share = second[0].1.to_u32()?;
                assert!(examined.borrow_mut().insert((first_share, second_share)));
                let joint_gain = u8::from(first_share == 3 && second_share == 2);
                Some(SharedFlowQuote {
                    sell_amount: if exact_out { Amount((10 - joint_gain).into()) } else { amount.clone() },
                    buy_amount: if exact_out { amount.clone() } else { Amount((10 + joint_gain).into()) },
                    steps: Vec::new(),
                })
            });
            assert!(complete);
            // The initial decision and four inner decision prefixes each
            // cost one replay, in addition to the 18 complete assignments.
            assert_eq!(stats.integer_replays, 1 + 4 + 18);
            assert!(!stats.integer_truncated);
            assert_eq!(examined.into_inner().len(), 18);
            let best = best.unwrap();
            if exact_out {
                assert_eq!(best.sell_amount.to_string(), "9");
            } else {
                assert_eq!(best.buy_amount.to_string(), "11");
            }
        }
    }

    #[test]
    fn ordered_branch_slots_count_failed_attempts_without_repricing_the_seed() {
        let (edges, _) = path(&["a", "b"]);
        let branches = [edges.as_slice(), edges.as_slice()];
        let mut stats = SearchStats::default();
        let selected = super::super::select_split(
            BTreeMap::new(),
            &branches,
            &Amount(4u32.into()),
            &[2u32.into(), 2u32.into()],
            None,
            super::super::BranchWork::Search(&|| true, &mut stats),
            |_, _| None,
        );
        assert!(selected.is_none());
        // Three distinct assignments, each reserving two branches and
        // one merged segment, even when the attempted settlement fails.
        assert_eq!(stats.branch_evaluations, 9);
        assert!(!stats.branch_truncated);
    }

    #[test]
    fn integer_search_distinguishes_capacity_from_scope_and_no_solution() {
        for (units, expected_replays, truncated, complete) in [
            (2u32, 1, false, true),   // No positive three-way partition.
            (12, 56, false, true),    // Root plus 55 failed assignments.
            (13, 1, true, false),     // 66 choices exceed 63 remaining slots.
            (33, 0, false, false),    // Outside small-order search.
        ] {
            let amount = Amount(units.into());
            let mut stats = SearchStats::default();
            let result = enumerate_integer_flows(&amount, None, false, &mut stats, &|| true, |split| {
                split(&amount, &[0, 1, 2], &BTreeMap::new())?;
                None
            });
            assert_eq!(result, (None, complete));
            assert_eq!(stats.integer_replays, expected_replays);
            assert_eq!(stats.integer_truncated, truncated);
        }
    }
}
