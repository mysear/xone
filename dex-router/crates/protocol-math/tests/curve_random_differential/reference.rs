use super::N;
use num_traits::{One, Zero};

pub const P: u64 = 1_000_000_000_000_000_000;
pub const FD: u64 = 10_000_000_000;
const AP: u64 = 100;

fn dist(a: &N, b: &N) -> N {
    if a >= b {
        a - b
    } else {
        b - a
    }
}

/// The old plain-2 implementation evaluates D_P as two separate divisions.
pub fn plain_d(x: &[N; 2], amp: &N) -> N {
    let sum = &x[0] + &x[1];
    if sum.is_zero() {
        return N::zero();
    }
    let mut d = sum.clone();
    let ann = amp * 2u8;
    for _ in 0..255 {
        let dp = (((&d * &d) / &x[0]) * &d / &x[1]) / 4u8;
        let old = d.clone();
        let num = ((&ann * &sum / AP) + &dp * 2u8) * &d;
        let den = (&(&ann - AP) * &d / AP) + &dp * 3u8;
        d = num / den;
        if dist(&d, &old) <= N::one() {
            return d;
        }
    }
    panic!("reference plain D did not converge")
}

pub fn plain_y(x: &N, xp: &[N; 2], amp: &N) -> N {
    let d = plain_d(xp, amp);
    let ann = amp * 2u8;
    let c = ((&d * &d) / (x * 2u8) * &d * AP) / (&ann * 2u8);
    let b = x + (&d * AP / &ann);
    let mut y = d.clone();
    for _ in 0..255 {
        let old = y.clone();
        y = (&y * &y + &c) / ((&y * 2u8 + &b) - &d);
        if dist(&y, &old) <= N::one() {
            return y;
        }
    }
    panic!("reference plain y did not converge")
}

pub fn invariant(xp: &[N], amp: &N, ng: bool) -> N {
    let sum = xp.iter().fold(N::zero(), |s, x| s + x);
    if sum.is_zero() {
        return N::zero();
    }
    let n = N::from(xp.len() as u64);
    let ann = amp * &n;
    let mut d = sum.clone();
    for _ in 0..255 {
        let mut dp = d.clone();
        if ng {
            for x in xp {
                dp = dp * &d / x;
            }
            dp /= n.pow(xp.len() as u32);
        } else {
            for x in xp {
                dp = dp * &d / (x * &n);
            }
        }
        let old = d.clone();
        let num = ((&ann * &sum / AP) + &dp * &n) * &d;
        let den = (&(&ann - AP) * &d / AP) + (&n + 1u8) * &dp;
        d = num / den;
        if dist(&d, &old) <= N::one() {
            return d;
        }
    }
    panic!("reference D did not converge")
}

pub fn solve_y(i: usize, j: usize, x: &N, xp: &[N], amp: &N, d: &N) -> N {
    let n = N::from(xp.len() as u64);
    let ann = amp * &n;
    let mut sum = N::zero();
    let mut c = d.clone();
    for (k, v) in xp.iter().enumerate() {
        if k == j {
            continue;
        }
        let v = if k == i { x } else { v };
        sum += v;
        c = c * d / (v * &n);
    }
    c = c * d * AP / (&ann * &n);
    let b = sum + d * AP / &ann;
    let mut y = d.clone();
    for _ in 0..255 {
        let old = y.clone();
        y = (&y * &y + &c) / ((&y * 2u8 + &b) - d);
        if dist(&y, &old) <= N::one() {
            return y;
        }
    }
    panic!("reference y did not converge")
}

pub fn normalize(b: &[N], rates: &[N]) -> Vec<N> {
    b.iter().zip(rates).map(|(b, r)| b * r / P).collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefQuote {
    pub out: N,
    pub next: Vec<N>,
    pub fee_raw: N,
    pub admin_raw: N,
    pub fee_rate: N,
}

pub fn old_quote(
    b: &[N],
    amp: &N,
    rates: &[N],
    fee: &N,
    admin: &N,
    input: &N,
    i: usize,
    j: usize,
) -> RefQuote {
    let xp = normalize(b, rates);
    let x = &xp[i] + input * &rates[i] / P;
    let d = invariant(&xp, amp, false);
    let y = solve_y(i, j, &x, &xp, amp, &d);
    if xp[j] <= y {
        return RefQuote {
            out: N::zero(),
            next: b.to_vec(),
            fee_raw: N::zero(),
            admin_raw: N::zero(),
            fee_rate: fee.clone(),
        };
    }
    let dy = &xp[j] - &y - 1u8;
    let fee_xp = &dy * fee / FD;
    let out = (&dy - &fee_xp) * P / &rates[j];
    let admin_xp = &fee_xp * admin / FD;
    let admin_raw = &admin_xp * P / &rates[j];
    let fee_raw = &fee_xp * P / &rates[j];
    let mut next = b.to_vec();
    next[i] += input;
    next[j] = &b[j] - &out - &admin_raw;
    RefQuote {
        out,
        next,
        fee_raw,
        admin_raw,
        fee_rate: fee.clone(),
    }
}

pub fn plain_quote(
    b: &[N; 2],
    amp: &N,
    rates: &[N; 2],
    fee: &N,
    admin: &N,
    input: &N,
    zfo: bool,
) -> RefQuote {
    let xp = normalize(b, rates);
    let i = usize::from(!zfo);
    let j = 1 - i;
    let x = &xp[i] + input * &rates[i] / P;
    let y = plain_y(&x, &[xp[0].clone(), xp[1].clone()], amp);
    if xp[j] <= y {
        return RefQuote {
            out: N::zero(),
            next: b.to_vec(),
            fee_raw: N::zero(),
            admin_raw: N::zero(),
            fee_rate: fee.clone(),
        };
    }
    let dy = &xp[j] - &y - 1u8;
    let fee_xp = &dy * fee / FD;
    let out = (&dy - &fee_xp) * P / &rates[j];
    let admin_xp = &fee_xp * admin / FD;
    let admin_raw = &admin_xp * P / &rates[j];
    let fee_raw = &fee_xp * P / &rates[j];
    let mut next = b.to_vec();
    next[i] += input;
    next[j] = &b[j] - &out - &admin_raw;
    RefQuote {
        out,
        next,
        fee_raw,
        admin_raw,
        fee_rate: fee.clone(),
    }
}

pub fn dynamic_fee(xpi: &N, xpj: &N, fee: &N, mult: &N) -> N {
    if mult <= &N::from(FD) {
        return fee.clone();
    }
    let sum = xpi + xpj;
    let square = &sum * &sum;
    let num = mult * fee;
    let den = ((mult - FD) * 4u8 * xpi * xpj / square) + FD;
    num / den
}

pub fn ng_quote(
    b: &[N],
    amp: &N,
    rates: &[N],
    fee: &N,
    admin: &N,
    mult: &N,
    input: &N,
    i: usize,
    j: usize,
) -> RefQuote {
    let xp = normalize(b, rates);
    let x = &xp[i] + input * &rates[i] / P;
    let d = invariant(&xp, amp, true);
    let y = solve_y(i, j, &x, &xp, amp, &d);
    if xp[j] <= y {
        return RefQuote {
            out: N::zero(),
            next: b.to_vec(),
            fee_raw: N::zero(),
            admin_raw: N::zero(),
            fee_rate: fee.clone(),
        };
    }
    let dy = &xp[j] - &y - 1u8;
    let fr = dynamic_fee(&((&xp[i] + &x) / 2u8), &((&xp[j] + &y) / 2u8), fee, mult);
    let fee_xp = &dy * &fr / FD;
    let out = (&dy - &fee_xp) * P / &rates[j];
    let admin_raw = (&fee_xp * admin / FD) * P / &rates[j];
    let fee_raw = &fee_xp * P / &rates[j];
    let mut next = b.to_vec();
    next[i] += input;
    next[j] = &b[j] - &out - &admin_raw;
    RefQuote {
        out,
        next,
        fee_raw,
        admin_raw,
        fee_rate: fr,
    }
}
