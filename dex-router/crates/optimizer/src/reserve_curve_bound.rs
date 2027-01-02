use num_bigint::BigUint;
use num_traits::{One, ToPrimitive, Zero};

const SLOPE_PARTS: u32 = 1 << 20;
const PRECISION_BITS: usize = 64;
pub(super) const MAX_CURVES: usize = 32;

/// A path's continuous output before integer rounding is A*x/(B+C*x).
pub(super) struct Curve {
    pub output: BigUint,
    pub input: BigUint,
    pub curvature: BigUint,
}

impl Curve {
    fn output_floor(&self, input: &BigUint) -> BigUint {
        &self.output * input / (&self.input + &self.curvature * input)
    }

    fn inverse(&self, output: &BigUint) -> Option<(BigUint, BigUint)> {
        let term = &self.curvature * output;
        (term < self.output).then(|| (&self.input * output, &self.output - term))
    }

    /// Approximate the quantity at the branch point for a single fill.
    pub(super) fn branch_total(&self, amount: &BigUint, quantity: Quantity) -> Option<BigUint> {
        match quantity {
            Quantity::Input => Some(self.output_floor(amount)),
            Quantity::Output => {
                let (n, d) = self.inverse(amount)?;
                Some(ceil_div(n, d))
            }
        }
    }

    /// Map only the first branch back through the untouched shared segment.
    /// Its neighbor is tried as well; the second branch gets the remainder.
    pub(super) fn first_fill(&self, branch: &BigUint, quantity: Quantity) -> Option<BigUint> {
        match quantity {
            Quantity::Input => self.inverse(branch).map(|(n, d)| n / d),
            Quantity::Output => Some(self.output_floor(branch)),
        }
    }

    fn input_at_slope(&self, numerator: &BigUint, denominator: &BigUint) -> BigUint {
        let root = ((&self.output * &self.input * denominator) / numerator).sqrt();
        if root <= self.input {
            return BigUint::zero();
        }
        (root - &self.input) / &self.curvature
    }

    fn intercept_upper(&self, numerator: &BigUint, denominator: &BigUint) -> BigUint {
        let output = &self.output * denominator;
        let input = &self.input * numerator;
        if input >= output {
            return BigUint::zero();
        }
        // At the maximum of f(x)-slope*x, the intercept is
        // (A+slope*B-2*sqrt(A*slope*B))/C. Round the square root down
        // and the scaled intercept up to preserve the upper bound.
        let root = ((&output * &input) << (2 * PRECISION_BITS)).sqrt();
        let high = ((output + input) << PRECISION_BITS) - (root << 1usize);
        ceil_div(high, denominator * &self.curvature)
    }
}

fn ceil_div(n: BigUint, d: BigUint) -> BigUint {
    (n + &d - BigUint::one()) / d
}

struct Envelope {
    numerator: BigUint,
    denominator: BigUint,
    intercept: BigUint,
}

#[derive(Clone, Copy)]
pub(super) enum Quantity {
    Input,
    Output,
}

impl Quantity {
    fn at_slope(self, curve: &Curve, numerator: &BigUint, denominator: &BigUint) -> BigUint {
        let input = curve.input_at_slope(numerator, denominator);
        match self {
            Self::Input => input,
            Self::Output => curve.output_floor(&input),
        }
    }
}

/// Find the last integer x where the left branch is at least as attractive
/// at x as the right at total-x, and whether their slopes agree there.
/// Even a one-atom change on a large order can switch the preferred branch. The shared
/// segment's sequential fills and rounding still need a full replay.
pub(super) fn equal_marginal_split(
    left: &Curve,
    right: &Curve,
    total: &BigUint,
    quantity: Quantity,
    can_continue: impl Fn() -> bool,
) -> Option<(BigUint, bool)> {
    // f'(x) = AB/(B+Cx)^2. For exact output the inverse derivative is
    // AB/(A-Cx)^2, and reaching the asymptote excludes that allocation.
    let denominator = |curve: &Curve, x: &BigUint| {
        let term = &curve.curvature * x;
        match quantity {
            Quantity::Input => Some(&curve.input + term),
            Quantity::Output => (term < curve.output).then(|| &curve.output - term),
        }
    };
    let a = &left.output * &left.input;
    let b = &right.output * &right.input;
    let (mut low, mut high) = (BigUint::zero(), total.clone());
    let mut exact = false;
    while &high - &low > BigUint::one() {
        if !can_continue() {
            return None;
        }
        let x = (&low + &high) >> 1usize;
        let preference = match (denominator(left, &x), denominator(right, &(total - &x))) {
            (None, None) => return None,
            (None, _) => std::cmp::Ordering::Less,
            (_, None) => std::cmp::Ordering::Greater,
            (Some(l), Some(r)) => {
                let dl = &a * &r * r;
                let dr = &b * &l * l;
                match quantity {
                    Quantity::Input => dl.cmp(&dr),
                    Quantity::Output => dr.cmp(&dl),
                }
            }
        };
        if !preference.is_lt() {
            low = x;
            exact = preference.is_eq();
        } else {
            high = x;
        }
    }
    Some((low, exact))
}

struct SlopeCurve<'a> {
    curve: &'a Curve,
    scaled: BigUint,
    normalized: BigUint,
    offset: BigUint,
    last_positive: u32,
}

impl<'a> SlopeCurve<'a> {
    fn new(curve: &'a Curve, numerator: &BigUint, denominator: &BigUint) -> Self {
        // Successive floor divisions by positive integers equal one division by their product.
        let scaled = &curve.output * &curve.input * denominator / numerator;
        let normalized = &scaled / (&curve.curvature * &curve.curvature);
        let offset = &curve.input / &curve.curvature;
        // The first input atom requires (B + C)^2 * mid <= scaled.
        let first = &curve.input + &curve.curvature;
        let last_positive = (&scaled / (&first * &first)).to_u32().unwrap_or(u32::MAX);
        Self { curve, scaled, normalized, offset, last_positive }
    }

    fn at_slope(&self, mid: u32, quantity: Quantity) -> BigUint {
        if mid > self.last_positive {
            return BigUint::zero();
        }
        let square = &self.normalized / mid;
        let root = square.to_u128().map_or_else(|| square.sqrt(), |n| n.isqrt().into());
        // floor(sqrt(scaled / mid) / C) - floor(B / C) can overshoot by one.
        // Check the exact inequality before using the rounded input for either side.
        let mut input = root - &self.offset;
        let mut denominator = &self.curve.input + &self.curve.curvature * &input;
        if &denominator * &denominator * mid > self.scaled {
            input -= 1u32;
            denominator -= &self.curve.curvature;
        }
        match quantity {
            Quantity::Input => input,
            Quantity::Output => &self.curve.output * input / denominator,
        }
    }
}

fn bracket_slopes(
    curves: &[Curve],
    max_rate: (&BigUint, &BigUint),
    amount: &BigUint,
    quantity: Quantity,
    can_continue: impl Fn() -> bool,
) -> Option<(BigUint, [u32; 2])> {
    let denominator = max_rate.1 * SLOPE_PARTS;
    let mut curved = Vec::new();
    let (mut lower, mut upper) = (0, SLOPE_PARTS);
    // The search only selects slopes to evaluate. Each resulting line is a
    // bound regardless of the integer approximation to the marginal demand.
    while upper - lower > 1 {
        if !can_continue() {
            return None;
        }
        if curved.is_empty() {
            curved.reserve(curves.len());
            for curve in curves.iter().filter(|curve| !curve.curvature.is_zero()) {
                curved.push(SlopeCurve::new(curve, max_rate.0, &denominator));
            }
        }
        let mid = (lower + upper) / 2;
        let total = curved.iter().map(|curve| {
            #[cfg(test)]
            if crate::reference_enabled() {
                return quantity.at_slope(curve.curve, &(max_rate.0 * mid), &denominator);
            }
            curve.at_slope(mid, quantity)
        }).sum::<BigUint>();
        if total >= *amount {
            lower = mid;
        } else {
            upper = mid;
        }
    }
    Some((denominator, [lower, upper]))
}

fn best_linear(curves: &[Curve]) -> Option<(usize, &Curve)> {
    curves
        .iter()
        .enumerate()
        .filter(|(_, curve)| curve.curvature.is_zero())
        .max_by(|(i, a), (j, b)| {
            (&a.output * &b.input)
                .cmp(&(&b.output * &a.input))
                .then_with(|| j.cmp(i))
        })
}

fn envelopes(
    curves: &[Curve],
    max_rate: (&BigUint, &BigUint),
    amount: &BigUint,
    quantity: Quantity,
    can_continue: impl Fn() -> bool,
) -> Vec<Envelope> {
    if curves.iter().all(|curve| curve.curvature.is_zero()) {
        return Vec::new();
    }
    let Some((denominator, slopes)) =
        bracket_slopes(curves, max_rate, amount, quantity, &can_continue)
    else {
        return Vec::new();
    };
    // A linear path contributes zero intercept only when the envelope's
    // slope is at least that path's rate.
    let linear_floor = best_linear(curves).map(|(_, curve)| curve);
    slopes
        .into_iter()
        .filter(|&slope| slope > 0)
        .map(|slope| (max_rate.0 * slope, denominator.clone()))
        .chain(linear_floor.map(|curve| (curve.output.clone(), curve.input.clone())))
        .take_while(|_| can_continue())
        .filter(|(n, d)| linear_floor.is_none_or(|curve| n * &curve.input >= d * &curve.output))
        .map(|(numerator, denominator)| {
            let intercept = curves
                .iter()
                .filter(|curve| !curve.curvature.is_zero())
                .map(|curve| curve.intercept_upper(&numerator, &denominator))
                .sum();
            Envelope {
                numerator,
                denominator,
                intercept,
            }
        })
        .collect()
}

/// Approximate the common marginal price on both sides of the target. Turn
/// the resulting path weights into integer proposals using cumulative floors.
/// The optimizer still replays the complete transaction amounts independently.
pub(super) fn split_proposals(
    curves: &[Curve],
    max_rate: (&BigUint, &BigUint),
    amount: &BigUint,
    quantity: Quantity,
    max_splits: usize,
    can_continue: impl Fn() -> bool,
) -> Vec<Vec<(usize, BigUint)>> {
    split_proposals_limited(
        curves,
        max_rate,
        amount,
        quantity,
        max_splits,
        usize::MAX,
        can_continue,
    )
}

pub(super) fn split_proposals_limited(
    curves: &[Curve],
    max_rate: (&BigUint, &BigUint),
    amount: &BigUint,
    quantity: Quantity,
    max_splits: usize,
    limit: usize,
    can_continue: impl Fn() -> bool,
) -> Vec<Vec<(usize, BigUint)>> {
    if limit == 0
        || !(2..=MAX_CURVES).contains(&curves.len())
        || max_splits < 2
        || curves.iter().all(|curve| curve.curvature.is_zero())
    {
        return Vec::new();
    }
    let Some((denominator, slopes)) =
        bracket_slopes(curves, max_rate, amount, quantity, &can_continue)
    else {
        return Vec::new();
    };
    let mut proposals = Vec::new();
    let curved_slopes = slopes
        .into_iter()
        .filter(|&slope| slope > 0)
        .map(|slope| (max_rate.0 * slope, denominator.clone(), None));
    let mut linear = curves
        .iter()
        .enumerate()
        .filter(|(_, curve)| curve.curvature.is_zero())
        .collect::<Vec<_>>();
    linear.sort_by(|(i, a), (j, b)| {
        (&b.output * &a.input)
            .cmp(&(&a.output * &b.input))
            .then_with(|| i.cmp(j))
    });
    let mut linear_slopes = linear
        .iter()
        .copied()
        .map(|(index, curve)| (curve.output.clone(), curve.input.clone(), Some(index)));
    // Keep the principal mixed and fully curved proposals first. The
    // remaining linear slopes offer fallbacks if a path cannot fill.
    let slopes = linear_slopes
        .next()
        .into_iter()
        .chain(curved_slopes)
        .chain(linear_slopes);
    let mut shared_remainders = Vec::new();
    for (numerator, denominator, linear_index) in slopes {
        if !can_continue() {
            break;
        }
        let mut weights = curves
            .iter()
            .enumerate()
            .filter(|(_, curve)| !curve.curvature.is_zero())
            .map(|(index, curve)| (index, quantity.at_slope(curve, &numerator, &denominator)))
            .filter(|(_, weight)| !weight.is_zero())
            .collect::<Vec<_>>();
        weights.sort_by(|(i, a), (j, b)| b.cmp(a).then_with(|| i.cmp(j)));
        weights.truncate(max_splits - usize::from(linear_index.is_some()));
        if let Some(index) = linear_index {
            let curved_total = weights.iter().map(|(_, weight)| weight).sum::<BigUint>();
            // Reserve slots for the remainder before choosing the curved
            // prefix. A full curved prefix can otherwise hide mixed splits.
            for count in 2..=linear.len().min(max_splits - 1) {
                if !can_continue() {
                    break;
                }
                let curved = &weights[..weights.len().min(max_splits - count)];
                if curved.is_empty() {
                    break;
                }
                let allocated = curved.iter().map(|(_, weight)| weight).sum::<BigUint>();
                if allocated >= *amount {
                    continue;
                }
                let remainder = amount - allocated;
                let share = &remainder / count;
                if share.is_zero() {
                    continue;
                }
                let mut shared = curved.to_vec();
                shared.push((index, &remainder - &share * (count - 1)));
                shared.extend(
                    linear
                        .iter()
                        .filter(|(other, _)| *other != index)
                        .take(count - 1)
                        .map(|(other, _)| (*other, share.clone())),
                );
                shared.sort_by_key(|(path, _)| *path);
                shared_remainders.push(shared);
            }
            if curved_total < *amount {
                weights.push((index, amount - curved_total));
            }
        }
        if weights.len() < 2 {
            continue;
        }
        weights.sort_by_key(|(index, _)| *index);
        let total = weights.iter().map(|(_, weight)| weight).sum::<BigUint>();
        let mut used = BigUint::zero();
        let mut prior = BigUint::zero();
        let mut proposal = Vec::new();
        for (index, weight) in weights {
            used += weight;
            let end = amount * &used / &total;
            if end > prior {
                proposal.push((index, &end - &prior));
            }
            prior = end;
        }
        if proposal.len() > 1 && !proposals.contains(&proposal) {
            proposals.push(proposal);
            if proposals.len() == limit {
                return proposals;
            }
        }
    }
    // Keep the existing single-remainder proposals ahead of these fallbacks.
    for proposal in shared_remainders.into_iter().take_while(|_| can_continue()) {
        if !proposals.contains(&proposal) {
            proposals.push(proposal);
            if proposals.len() == limit {
                return proposals;
            }
        }
    }
    if let Some(center) = proposals.first().cloned() {
        // Integer settlement can favor a nearby split even when the smooth
        // model favors the center. Move one atom without dropping a leg.
        let atom = BigUint::one();
        'neighbors: for (donor, (_, amount)) in center.iter().enumerate() {
            if amount <= &atom {
                continue;
            }
            for receiver in (0..center.len()).filter(|&receiver| receiver != donor) {
                if !can_continue() {
                    break 'neighbors;
                }
                let mut neighbor = center.clone();
                neighbor[donor].1 -= &atom;
                neighbor[receiver].1 += &atom;
                if !proposals.contains(&neighbor) {
                    proposals.push(neighbor);
                    if proposals.len() == limit {
                        return proposals;
                    }
                }
            }
        }
    }
    proposals
}

pub(super) fn output_upper(
    curves: &[Curve],
    max_rate: (&BigUint, &BigUint),
    input: &BigUint,
    can_continue: impl Fn() -> bool,
) -> Option<BigUint> {
    if let [curve] = curves {
        return Some(&curve.output * input / (&curve.input + &curve.curvature * input));
    }
    if curves.is_empty() || curves.len() > MAX_CURVES {
        return None;
    }
    envelopes(curves, max_rate, input, Quantity::Input, can_continue)
        .into_iter()
        .map(|line| {
            let linear = ceil_div((line.numerator * input) << PRECISION_BITS, line.denominator);
            (linear + line.intercept) >> PRECISION_BITS
        })
        .min()
}

pub(super) fn input_lower(
    curves: &[Curve],
    max_rate: (&BigUint, &BigUint),
    output: &BigUint,
    selected_input: &BigUint,
    can_continue: impl Fn() -> bool,
) -> Option<BigUint> {
    if let [curve] = curves {
        let capacity = &curve.curvature * output;
        if curve.output <= capacity {
            return None;
        }
        return Some(ceil_div(&curve.input * output, &curve.output - capacity));
    }
    if curves.is_empty() || curves.len() > MAX_CURVES {
        return None;
    }
    let scaled_output = output << PRECISION_BITS;
    envelopes(
        curves,
        max_rate,
        selected_input,
        Quantity::Input,
        &can_continue,
    )
    .into_iter()
    .chain(envelopes(
        curves,
        max_rate,
        output,
        Quantity::Output,
        can_continue,
    ))
    .filter(|line| scaled_output > line.intercept)
    .map(|line| {
        ceil_div(
            (&scaled_output - line.intercept) * line.denominator,
            line.numerator << PRECISION_BITS,
        )
    })
    .max()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_slopes_match_full_precision_in_both_directions() {
        let mut seed = 0x517c_c1b7_2722_0a95u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            seed
        };
        for bits in [0usize, 16, 64, 112, 256, 512] {
            for _ in 0..32 {
                let curve = Curve {
                    output: (BigUint::from(next() | 1) << bits) + next(),
                    input: (BigUint::from(next() | 1) << bits) + next(),
                    curvature: (BigUint::from(next() | 1) << (bits / 2)) + next(),
                };
                let numerator = BigUint::from(next() | 1);
                let denominator = BigUint::from(next() | 1) * SLOPE_PARTS;
                let sample = SlopeCurve::new(&curve, &numerator, &denominator);
                let last = sample.last_positive;
                let random = (next() % u64::from(SLOPE_PARTS)) as u32 + 1;
                for mid in [1, SLOPE_PARTS, random, last.max(1), last.saturating_add(1)] {
                    for quantity in [Quantity::Input, Quantity::Output] {
                        assert_eq!(
                            sample.at_slope(mid, quantity),
                            quantity.at_slope(&curve, &(&numerator * mid), &denominator)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn normalized_slopes_keep_exact_square_boundaries() {
        for (square, expected) in [(783u32, 2u32), (784, 3), (785, 3)] {
            let curve = Curve { output: square.into(), input: 13u32.into(), curvature: 5u32.into() };
            let sample = SlopeCurve::new(&curve, &curve.input, &7u32.into());
            assert_eq!(sample.at_slope(7, Quantity::Input), expected.into());
            assert_eq!(sample.at_slope(7, Quantity::Output), curve.output_floor(&expected.into()));
        }
    }

    #[test]
    fn reverse_first_fill_distinguishes_exact_and_fractional_crossings() {
        let curve = |n: u32| Curve {
            output: n.into(),
            input: n.into(),
            curvature: 1u32.into(),
        };
        for quantity in [Quantity::Input, Quantity::Output] {
            for (total, exact) in [(70u32, true), (71, false)] {
                assert_eq!(
                    equal_marginal_split(&curve(300), &curve(400), &total.into(), quantity, || true),
                    Some((30u32.into(), exact))
                );
            }
        }
    }

    #[test]
    fn shared_segment_rounds_branch_units_and_rejects_unreachable_outputs() {
        let curve = Curve {
            output: 200u32.into(),
            input: 100u32.into(),
            curvature: 1u32.into(),
        };
        let q = 40u32.into();
        assert_eq!(curve.branch_total(&q, Quantity::Input), Some(57u32.into()));
        assert_eq!(curve.first_fill(&q, Quantity::Output), Some(57u32.into()));
        let q = 41u32.into();
        assert_eq!(curve.branch_total(&q, Quantity::Output), Some(26u32.into()));
        assert_eq!(curve.first_fill(&q, Quantity::Input), Some(25u32.into()));
        for output in [200u32, 201] {
            assert_eq!(curve.branch_total(&output.into(), Quantity::Output), None);
            assert_eq!(curve.first_fill(&output.into(), Quantity::Input), None);
        }
    }

    #[test]
    fn mixed_split_assigns_the_remainder_at_the_best_linear_rate() {
        let curves = [
            Curve {
                output: 200u32.into(),
                input: 100u32.into(),
                curvature: 1u32.into(),
            },
            Curve {
                output: 1u32.into(),
                input: 2u32.into(),
                curvature: 0u32.into(),
            },
        ];
        for quantity in [Quantity::Input, Quantity::Output] {
            let proposals = split_proposals(
                &curves,
                (&2u32.into(), &1u32.into()),
                &150u32.into(),
                quantity,
                2,
                || true,
            );
            assert!(proposals.contains(&vec![(0, 100u32.into()), (1, 50u32.into())]));
        }
    }

    #[test]
    fn mixed_split_proposes_an_alternative_linear_path() {
        let curves = [
            Curve {
                output: 200u32.into(),
                input: 100u32.into(),
                curvature: 1u32.into(),
            },
            Curve {
                output: 1u32.into(),
                input: 2u32.into(),
                curvature: 0u32.into(),
            },
            Curve {
                output: 8u32.into(),
                input: 25u32.into(),
                curvature: 0u32.into(),
            },
        ];
        let proposals = split_proposals(
            &curves,
            (&2u32.into(), &1u32.into()),
            &200u32.into(),
            Quantity::Input,
            2,
            || true,
        );
        assert!(proposals.contains(&vec![(0, 100u32.into()), (1, 100u32.into())]));
        assert!(proposals.contains(&vec![(0, 150u32.into()), (2, 50u32.into())]));
        let proposals = split_proposals(
            &curves,
            (&2u32.into(), &1u32.into()),
            &200u32.into(),
            Quantity::Input,
            3,
            || true,
        );
        assert!(proposals.contains(&vec![
            (0, 100u32.into()),
            (1, 50u32.into()),
            (2, 50u32.into())
        ]));
    }
}
