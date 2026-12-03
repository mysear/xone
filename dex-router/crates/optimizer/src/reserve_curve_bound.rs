use num_bigint::BigUint;
use num_traits::{One, Zero};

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
            Self::Output => &curve.output * &input / (&curve.input + &curve.curvature * &input),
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
    let (mut lower, mut upper) = (0, SLOPE_PARTS);
    // The search only selects slopes to evaluate. Each resulting line is a
    // bound regardless of the integer approximation to the marginal demand.
    while upper - lower > 1 {
        if !can_continue() {
            return None;
        }
        let mid = (lower + upper) / 2;
        let numerator = max_rate.0 * mid;
        let total = curves
            .iter()
            .filter(|curve| !curve.curvature.is_zero())
            .map(|curve| quantity.at_slope(curve, &numerator, &denominator))
            .sum::<BigUint>();
        if total >= *amount {
            lower = mid;
        } else {
            upper = mid;
        }
    }
    Some((denominator, [lower, upper]))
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
    let linear_floor = curves
        .iter()
        .filter(|curve| curve.curvature.is_zero())
        .max_by(|a, b| (&a.output * &b.input).cmp(&(&b.output * &a.input)));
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
    if !(2..=MAX_CURVES).contains(&curves.len())
        || max_splits < 2
        || curves.iter().any(|curve| curve.curvature.is_zero())
    {
        return Vec::new();
    }
    let Some((denominator, slopes)) =
        bracket_slopes(curves, max_rate, amount, quantity, &can_continue)
    else {
        return Vec::new();
    };
    let mut proposals = Vec::new();
    for slope in slopes.into_iter().filter(|&slope| slope > 0) {
        if !can_continue() {
            break;
        }
        let numerator = max_rate.0 * slope;
        let mut weights = curves
            .iter()
            .map(|curve| quantity.at_slope(curve, &numerator, &denominator))
            .enumerate()
            .filter(|(_, weight)| !weight.is_zero())
            .collect::<Vec<_>>();
        weights.sort_by(|(i, a), (j, b)| b.cmp(a).then_with(|| i.cmp(j)));
        weights.truncate(max_splits);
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
