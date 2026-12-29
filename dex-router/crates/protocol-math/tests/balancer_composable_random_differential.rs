//! Independent random differential checks for Balancer Composable Stable v6.
//!
//! The `reference` module is a standalone transcription of the integer
//! operation order in the pinned StableMath.sol.  It deliberately does not
//! call xone-protocol-math.  `md`/`mu` are FixedPoint.mulDown/mulUp, `dd`/`du`
//! are the corresponding scalar divisions, and every Newton step follows the
//! Solidity floor/ceiling at the point where the contract performs it.
//!
//! The repository contains pinned revision metadata,
//! `integration/tools/reference/balancer-multi/ComposableMathHarness.sol`,
//! and real-contract JSON fixtures.  The complete upstream Solidity tree is
//! not vendored in this worktree, so those artifacts are the source evidence.
//! Callback-only obligations outside the published math entry points are not
//! guessed here.

use num_bigint::BigUint;
use num_traits::{One, Zero};
use serde_json::Value;
use std::collections::BTreeMap;
use xone_protocol_math::balancer_composable as prod;

const ONE: u64 = 1_000_000_000_000_000_000;
const P: u32 = 1000;

mod reference {
    use super::{BigUint, One, Zero, ONE, P};

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Q {
        pub out: BigUint,
        pub next: Vec<BigUint>,
    }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct B {
        pub out: BigUint,
        pub next: Vec<BigUint>,
        pub supply: BigUint,
    }

    fn checked(x: &BigUint) -> Result<(), String> {
        if x.bits() > 256 {
            Err("BALANCER_COMPOSABLE_UINT256".into())
        } else {
            Ok(())
        }
    }
    fn add(a: &BigUint, b: &BigUint) -> Result<BigUint, String> {
        let x = a + b;
        checked(&x)?;
        Ok(x)
    }
    fn mul(a: &BigUint, b: &BigUint) -> Result<BigUint, String> {
        let x = a * b;
        checked(&x)?;
        Ok(x)
    }
    fn sub(a: &BigUint, b: &BigUint) -> Result<BigUint, String> {
        if a < b {
            Err("BALANCER_COMPOSABLE_UNDERFLOW".into())
        } else {
            Ok(a - b)
        }
    }
    // FixedPoint.divDown floors at every contract division boundary.
    fn down(a: &BigUint, b: &BigUint) -> Result<BigUint, String> {
        if b.is_zero() {
            Err("BALANCER_COMPOSABLE_ZERO_DIVISION".into())
        } else {
            Ok(a / b)
        }
    }
    // FixedPoint.divUp is the Solidity ceiling formula for non-zero numerators.
    fn up(a: &BigUint, b: &BigUint) -> Result<BigUint, String> {
        if b.is_zero() {
            Err("BALANCER_COMPOSABLE_ZERO_DIVISION".into())
        } else if a.is_zero() {
            Ok(a.clone())
        } else {
            Ok((a - 1u8) / b + 1u8)
        }
    }
    fn md(a: &BigUint, b: &BigUint) -> Result<BigUint, String> {
        down(&mul(a, b)?, &BigUint::from(ONE))
    }
    fn mu(a: &BigUint, b: &BigUint) -> Result<BigUint, String> {
        up(&mul(a, b)?, &BigUint::from(ONE))
    }
    fn dd(a: &BigUint, b: &BigUint) -> Result<BigUint, String> {
        down(&mul(a, &BigUint::from(ONE))?, b)
    }
    fn du(a: &BigUint, b: &BigUint) -> Result<BigUint, String> {
        up(&mul(a, &BigUint::from(ONE))?, b)
    }
    fn near(a: &BigUint, b: &BigUint) -> bool {
        if a > b {
            a - b <= BigUint::one()
        } else {
            b - a <= BigUint::one()
        }
    }
    fn sum(xs: &[BigUint]) -> Result<BigUint, String> {
        xs.iter().try_fold(BigUint::zero(), |a, b| add(&a, b))
    }
    fn comp(x: &BigUint) -> BigUint {
        if x >= &BigUint::from(ONE) {
            BigUint::zero()
        } else {
            BigUint::from(ONE) - x
        }
    }
    fn validate(
        b: &[BigUint],
        amp: &BigUint,
        s: &[BigUint],
        fee: &BigUint,
        input: &BigUint,
    ) -> Result<(), String> {
        if !(2..=5).contains(&b.len()) || b.len() != s.len() {
            return Err("BALANCER_COMPOSABLE_LENGTH".into());
        }
        for x in [amp, fee, input] {
            checked(x)?
        }
        if amp < &BigUint::from(1000u32) || amp > &BigUint::from(5_000_000u32) {
            return Err("BALANCER_COMPOSABLE_AMP".into());
        }
        if fee > &BigUint::from(ONE) {
            return Err("BALANCER_COMPOSABLE_FEE".into());
        }
        if input.is_zero() {
            return Err("ZERO_INPUT".into());
        }
        for (x, k) in b.iter().zip(s) {
            if x.bits() > 112 {
                return Err("BALANCER_COMPOSABLE_UINT112".into());
            }
            if x.is_zero() {
                return Err("INSUFFICIENT_LIQUIDITY".into());
            }
            checked(k)?;
            if k.is_zero() {
                return Err("BALANCER_COMPOSABLE_SCALE".into());
            }
        }
        Ok(())
    }
    // StableMath floors P_D token by token and floors the Newton quotient
    // before applying the one-unit convergence check.
    pub fn invariant(a: &BigUint, b: &[BigUint]) -> Result<BigUint, String> {
        let n = BigUint::from(b.len());
        let p = BigUint::from(P);
        let s = sum(b)?;
        if s.is_zero() {
            return Ok(s);
        };
        let ann = mul(a, &n)?;
        let mut d = s.clone();
        for _ in 0..255 {
            let mut dp = d.clone();
            for x in b {
                dp = down(&mul(&dp, &d)?, &mul(x, &n)?)?;
            }
            let prev = d;
            let num = mul(&add(&down(&mul(&ann, &s)?, &p)?, &mul(&dp, &n)?)?, &prev)?;
            let den = add(
                &down(&mul(&sub(&ann, &p)?, &prev)?, &p)?,
                &mul(&(&n + 1u8), &dp)?,
            )?;
            d = down(&num, &den)?;
            if near(&d, &prev) {
                return Ok(d);
            }
        }
        Err("BALANCER_COMPOSABLE_INVARIANT_CONVERGENCE".into())
    }
    // StableMath keeps P_D order, rounds C and initial y upward, and rounds
    // every Newton update upward.
    fn token_balance(
        a: &BigUint,
        b: &[BigUint],
        d: &BigUint,
        index: usize,
    ) -> Result<BigUint, String> {
        let n = BigUint::from(b.len());
        let ann = mul(a, &n)?;
        let p = BigUint::from(P);
        let mut pd = mul(&b[0], &n)?;
        for x in &b[1..] {
            pd = down(&mul(&mul(&pd, x)?, &n)?, d)?;
        }
        let s = sub(&sum(b)?, &b[index])?;
        let c = mul(&mul(&up(&mul(d, d)?, &mul(&ann, &pd)?)?, &p)?, &b[index])?;
        let lin = add(&s, &mul(&down(d, &ann)?, &p)?)?;
        let mut y = up(&add(&mul(d, d)?, &c)?, &add(d, &lin)?)?;
        for _ in 0..255 {
            let prev = y;
            y = up(
                &add(&mul(&prev, &prev)?, &c)?,
                &sub(&add(&mul(&prev, &BigUint::from(2u8))?, &lin)?, d)?,
            )?;
            if near(&y, &prev) {
                return Ok(y);
            }
        }
        Err("BALANCER_COMPOSABLE_BALANCE_CONVERGENCE".into())
    }
    fn regular_indices(
        len: usize,
        bpt: usize,
        i: usize,
        j: usize,
    ) -> Result<(usize, usize), String> {
        if !(3..=6).contains(&len) {
            return Err("BALANCER_COMPOSABLE_LENGTH".into());
        }
        if [i, j, bpt].iter().any(|&x| x >= len) || i == j {
            return Err("BALANCER_COMPOSABLE_INDEX".into());
        }
        if i == bpt || j == bpt {
            return Err("BALANCER_COMPOSABLE_BPT_REQUIRES_SUPPLY".into());
        }
        Ok((i - usize::from(i > bpt), j - usize::from(j > bpt)))
    }
    // Exact-in charges mulUp before scaling the net input.
    pub fn exact_in(
        raw: &[BigUint],
        a: &BigUint,
        s: &[BigUint],
        fee: &BigUint,
        input: &BigUint,
        i: usize,
        j: usize,
        bpt: usize,
    ) -> Result<Q, String> {
        if s.len() != raw.len() {
            return Err("BALANCER_COMPOSABLE_LENGTH".into());
        };
        let (ii, jj) = regular_indices(raw.len(), bpt, i, j)?;
        if s[bpt] != BigUint::from(ONE) || raw[bpt].bits() > 112 {
            return Err("BALANCER_COMPOSABLE_BPT_STATE".into());
        };
        let mut b = Vec::new();
        let mut f = Vec::new();
        for k in 0..raw.len() {
            if k != bpt {
                b.push(raw[k].clone());
                f.push(s[k].clone())
            }
        }
        validate(&b, a, &f, fee, input)?;
        let net = sub(input, &mu(input, fee)?)?;
        let mut x = b
            .iter()
            .zip(&f)
            .map(|(v, z)| md(v, z))
            .collect::<Result<Vec<_>, _>>()?;
        let d = invariant(a, &x)?;
        x[ii] = add(&x[ii], &md(&net, &f[ii])?)?;
        let y = token_balance(a, &x, &d, jj)?;
        let out = dd(&sub(&sub(&x[jj], &y)?, &BigUint::one())?, &f[jj])?;
        if out.is_zero() || out >= raw[j] {
            return Err("INSUFFICIENT_OUTPUT".into());
        };
        let mut next = raw.to_vec();
        next[i] = add(&raw[i], input)?;
        if next[i].bits() > 112 {
            return Err("BALANCER_COMPOSABLE_UINT112".into());
        };
        next[j] = sub(&raw[j], &out)?;
        Ok(Q { out, next })
    }
    // Exact-out removes scaled output first, then uses divUp for scale and
    // fee gross-up independently from exact-in.
    pub fn exact_out(
        raw: &[BigUint],
        a: &BigUint,
        s: &[BigUint],
        fee: &BigUint,
        out: &BigUint,
        i: usize,
        j: usize,
        bpt: usize,
    ) -> Result<Q, String> {
        if s.len() != raw.len() {
            return Err("BALANCER_COMPOSABLE_LENGTH".into());
        };
        let (ii, jj) = regular_indices(raw.len(), bpt, i, j)?;
        if s[bpt] != BigUint::from(ONE) || raw[bpt].bits() > 112 {
            return Err("BALANCER_COMPOSABLE_BPT_STATE".into());
        };
        if out.is_zero() {
            return Err("EXACT_OUT_ZERO_OUTPUT".into());
        };
        let mut b = Vec::new();
        let mut f = Vec::new();
        for k in 0..raw.len() {
            if k != bpt {
                b.push(raw[k].clone());
                f.push(s[k].clone())
            }
        }
        validate(&b, a, &f, fee, out)?;
        if fee >= &BigUint::from(ONE) {
            return Err("BALANCER_COMPOSABLE_FEE".into());
        };
        if out >= &raw[j] {
            return Err("INSUFFICIENT_LIQUIDITY".into());
        };
        let mut x = b
            .iter()
            .zip(&f)
            .map(|(v, z)| md(v, z))
            .collect::<Result<Vec<_>, _>>()?;
        let d = invariant(a, &x)?;
        x[jj] = sub(&x[jj], &md(out, &f[jj])?)?;
        let y = token_balance(a, &x, &d, ii)?;
        let sin = add(&sub(&y, &x[ii])?, &BigUint::one())?;
        let rin = du(&sin, &f[ii])?;
        let amount = du(&rin, &sub(&BigUint::from(ONE), fee)?)?;
        if amount.is_zero() {
            return Err("INSUFFICIENT_OUTPUT".into());
        };
        let mut next = raw.to_vec();
        next[i] = add(&raw[i], &amount)?;
        if next[i].bits() > 112 {
            return Err("BALANCER_COMPOSABLE_UINT112".into());
        };
        next[j] = sub(&raw[j], out)?;
        Ok(Q { out: amount, next })
    }
    pub fn bpt_given_in(
        b: &[BigUint],
        a: &BigUint,
        fee: &BigUint,
        input: &BigUint,
        supply: &BigUint,
        d: &BigUint,
        index: usize,
        join: bool,
    ) -> Result<BigUint, String> {
        let one = BigUint::from(ONE);
        let total = sum(b)?;
        if join {
            let mut ratios = Vec::new();
            let mut wr = BigUint::zero();
            for (k, x) in b.iter().enumerate() {
                let amount = if k == index {
                    input.clone()
                } else {
                    BigUint::zero()
                };
                let r = dd(&add(x, &amount)?, x)?;
                wr = add(&wr, &md(&r, &dd(x, &total)?)?)?;
                ratios.push(r)
            }
            let mut next = b.to_vec();
            for k in 0..next.len() {
                let amount = if k == index {
                    input.clone()
                } else {
                    BigUint::zero()
                };
                let net = if ratios[k] > wr {
                    let nont = md(&b[k], &sub(&wr, &one)?)?;
                    let tax = sub(&amount, &nont)?;
                    add(&nont, &md(&tax, &sub(&one, fee)?)?)?
                } else {
                    amount
                };
                next[k] = add(&b[k], &net)?
            }
            let ratio = dd(&invariant(a, &next)?, d)?;
            if ratio > one {
                md(supply, &(ratio - one))
            } else {
                Ok(BigUint::zero())
            }
        } else {
            if input >= supply {
                return Err("BALANCER_COMPOSABLE_SUPPLY".into());
            };
            let nd = mu(&du(&sub(supply, input)?, supply)?, d)?;
            let y = token_balance(a, b, &nd, index)?;
            let gross = sub(&b[index], &y)?;
            let tax = mu(&gross, &comp(&dd(&b[index], &total)?))?;
            let nont = sub(&gross, &tax)?;
            add(&nont, &md(&tax, &sub(&one, fee)?)?)
        }
    }
    pub fn bpt_exact_in(
        raw: &[BigUint],
        a: &BigUint,
        s: &[BigUint],
        fee: &BigUint,
        input: &BigUint,
        supply: &BigUint,
        index: usize,
        join: bool,
    ) -> Result<B, String> {
        validate(raw, a, s, fee, input)?;
        if index >= raw.len() {
            return Err("BALANCER_COMPOSABLE_INDEX".into());
        };
        checked(supply)?;
        if supply.is_zero() {
            return Err("BALANCER_COMPOSABLE_SUPPLY".into());
        };
        let b = raw
            .iter()
            .zip(s)
            .map(|(v, z)| md(v, z))
            .collect::<Result<Vec<_>, _>>()?;
        let d = invariant(a, &b)?;
        let scaled = if join {
            md(input, &s[index])?
        } else {
            input.clone()
        };
        let out = bpt_given_in(&b, a, fee, &scaled, supply, &d, index, join)?;
        let mut next = raw.to_vec();
        let (amt, ns) = if join {
            next[index] = add(&raw[index], input)?;
            if next[index].bits() > 112 {
                return Err("BALANCER_COMPOSABLE_UINT112".into());
            };
            (out.clone(), add(supply, &out)?)
        } else {
            let out_raw = dd(&out, &s[index])?;
            if out_raw >= raw[index] {
                return Err("INSUFFICIENT_OUTPUT".into());
            };
            next[index] = sub(&raw[index], &out_raw)?;
            (out_raw, sub(supply, input)?)
        };
        if amt.is_zero() {
            return Err("INSUFFICIENT_OUTPUT".into());
        };
        Ok(B {
            out: amt,
            next,
            supply: ns,
        })
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Rate {
        pub current: BigUint,
        pub old: BigUint,
    }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Cache {
        pub rate: Rate,
        pub duration: u32,
        pub expires: u32,
    }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct SV {
        pub virtual_supply: BigUint,
        pub pending: BigUint,
        pub actual: BigUint,
        pub invariant: BigUint,
    }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Swap {
        pub amount_in: BigUint,
        pub amount_out: BigUint,
        pub next: Vec<BigUint>,
        pub total: BigUint,
        pub actual: BigUint,
        pub before_fee: BigUint,
        pub after_fee: BigUint,
        pub last_inv: BigUint,
        pub last_amp: BigUint,
        pub rates: Vec<Option<Rate>>,
    }
    fn protocol_bpt(supply: &BigUint, ownership: &BigUint) -> Result<BigUint, String> {
        down(&mul(supply, ownership)?, &comp(ownership))
    }
    fn ownership(
        balances: &[BigUint],
        bpt: usize,
        rates: &[Option<Rate>],
        policy: &[bool],
        pool_wide: bool,
        amp: &BigUint,
        scaled: &[BigUint],
        total: &BigUint,
        last: &BigUint,
        swap_fee: &BigUint,
        yield_fee: &BigUint,
    ) -> Result<BigUint, String> {
        let indices = (0..balances.len())
            .filter(|&i| i != bpt)
            .collect::<Vec<_>>();
        let adjusted = indices
            .iter()
            .zip(scaled)
            .map(|(&i, x)| match &rates[i] {
                Some(r) => down(&mul(x, &r.old)?, &r.current),
                None => Ok(x.clone()),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut swap = if adjusted == scaled {
            total.clone()
        } else {
            invariant(amp, &adjusted)?
        };
        let non_exempt = if pool_wide {
            swap = swap.min(total.clone()).max(last.clone());
            if policy[0] {
                swap.clone()
            } else {
                total.clone()
            }
        } else {
            let chosen = indices
                .iter()
                .zip(scaled.iter().zip(&adjusted))
                .map(|(&i, (cur, adj))| if policy[i] { adj.clone() } else { cur.clone() })
                .collect::<Vec<_>>();
            if chosen == *scaled {
                total.clone()
            } else if chosen == adjusted {
                swap.clone()
            } else {
                invariant(amp, &chosen)?
            }
        };
        let sg = &swap - (&swap).min(last);
        let yg = &non_exempt - (&non_exempt).min(&swap);
        let sf = md(&dd(&sg, total)?, swap_fee)?;
        let yf = md(&dd(&yg, total)?, yield_fee)?;
        add(&sf, &yf)
    }
    pub fn supply_view(
        balances: &[BigUint],
        scales: &[BigUint],
        bpt: usize,
        rates: &[Option<Rate>],
        policy: &[bool],
        pool_wide: bool,
        total: &BigUint,
        last_amp: &BigUint,
        last_inv: &BigUint,
        swap_fee: &BigUint,
        yield_fee: &BigUint,
    ) -> Result<SV, String> {
        if !(3..=6).contains(&balances.len())
            || scales.len() != balances.len()
            || rates.len() != balances.len()
            || bpt >= balances.len()
        {
            return Err("BALANCER_COMPOSABLE_LENGTH".into());
        }
        if scales[bpt] != BigUint::from(ONE) || rates[bpt].is_some() {
            return Err("BALANCER_COMPOSABLE_BPT_STATE".into());
        }
        if balances.iter().any(|x| x.bits() > 112) {
            return Err("BALANCER_COMPOSABLE_UINT112".into());
        }
        if !(BigUint::from(P)..=BigUint::from(5_000_000u32)).contains(last_amp)
            || last_inv.bits() > 233
            || swap_fee > &BigUint::from(ONE)
            || yield_fee > &BigUint::from(ONE)
        {
            return Err("BALANCER_COMPOSABLE_FEE_STATE".into());
        }
        if !pool_wide && policy.len() != rates.len() {
            return Err("BALANCER_COMPOSABLE_YIELD_EXEMPTION".into());
        }
        let virtual_supply = sub(total, &balances[bpt])?;
        let scaled = (0..balances.len())
            .filter(|&i| i != bpt)
            .map(|i| md(&balances[i], &scales[i]))
            .collect::<Result<Vec<_>, _>>()?;
        let inv = invariant(last_amp, &scaled)?;
        let own = if pool_wide && inv <= *last_inv {
            BigUint::zero()
        } else {
            ownership(
                balances, bpt, rates, policy, pool_wide, last_amp, &scaled, &inv, last_inv,
                swap_fee, yield_fee,
            )?
        };
        let pending = protocol_bpt(&virtual_supply, &own)?;
        Ok(SV {
            virtual_supply: virtual_supply.clone(),
            pending,
            actual: add(&virtual_supply, &protocol_bpt(&virtual_supply, &own)?)?,
            invariant: inv,
        })
    }
    pub fn refresh(
        scales: &[BigUint],
        caches: &[Option<Cache>],
        bpt: usize,
        timestamp: u64,
        providers: &[BigUint],
    ) -> Result<(Vec<Option<Cache>>, Vec<BigUint>), String> {
        if !(3..=6).contains(&caches.len()) || caches.len() != scales.len() || bpt >= caches.len() {
            return Err("BALANCER_COMPOSABLE_LENGTH".into());
        };
        if caches[bpt].is_some() || scales[bpt] != BigUint::from(ONE) {
            return Err("BALANCER_COMPOSABLE_BPT_STATE".into());
        };
        let mut next = caches.to_vec();
        let mut effective = Vec::with_capacity(caches.len());
        for i in 0..next.len() {
            if let Some(c) = next[i].as_mut() {
                if timestamp > u64::from(c.expires) {
                    let current = providers[i].clone();
                    if current.bits() > 96 {
                        return Err("BALANCER_COMPOSABLE_RATE_WIDTH".into());
                    };
                    c.expires = timestamp
                        .checked_add(u64::from(c.duration))
                        .and_then(|x| u32::try_from(x).ok())
                        .ok_or_else(|| "BALANCER_COMPOSABLE_CACHE_EXPIRY".to_owned())?;
                    c.rate.current = current
                };
                if c.rate.current.bits() > 96 || c.rate.old.bits() > 96 {
                    return Err("BALANCER_COMPOSABLE_RATE_WIDTH".into());
                };
                effective.push(md(&scales[i], &c.rate.current)?)
            } else {
                checked(&scales[i])?;
                effective.push(scales[i].clone())
            }
        }
        Ok((next, effective))
    }
    fn bpt_given_out(
        b: &[BigUint],
        a: &BigUint,
        fee: &BigUint,
        output: &BigUint,
        supply: &BigUint,
        d: &BigUint,
        index: usize,
        join: bool,
    ) -> Result<BigUint, String> {
        let comp_fee = comp(fee);
        let total = sum(b)?;
        if join {
            let ratio = du(&add(supply, output)?, supply)?;
            let target = mu(&ratio, d)?;
            let balance = &b[index];
            let amount = sub(&token_balance(a, b, &target, index)?, balance)?;
            let taxable = mu(&amount, &comp(&dd(balance, &total)?))?;
            add(&sub(&amount, &taxable)?, &du(&taxable, &comp_fee)?)
        } else {
            let mut ratios = Vec::new();
            let mut weighted = BigUint::zero();
            for (i, balance) in b.iter().enumerate() {
                let amount = if i == index { output } else { &BigUint::zero() };
                let ratio = du(&sub(balance, amount)?, balance)?;
                weighted = add(&weighted, &mu(&ratio, &du(balance, &total)?)?)?;
                ratios.push(ratio)
            }
            let mut next = Vec::new();
            for (i, (balance, ratio)) in b.iter().zip(ratios).enumerate() {
                let amount = if i == index { output } else { &BigUint::zero() };
                let gross = if weighted > ratio {
                    let nont = md(balance, &comp(&weighted))?;
                    let taxable = sub(amount, &nont)?;
                    add(&nont, &du(&taxable, &comp_fee)?)?
                } else {
                    amount.clone()
                };
                next.push(sub(balance, &gross)?)
            }
            let ratio = dd(&invariant(a, &next)?, d)?;
            mu(supply, &comp(&ratio))
        }
    }
    pub fn swap(
        balances: &[BigUint],
        scales: &[BigUint],
        bpt: usize,
        rates: &[Option<Rate>],
        policy: &[bool],
        pool_wide: bool,
        total: &BigUint,
        last_amp: &BigUint,
        last_inv: &BigUint,
        protocol_fee: &BigUint,
        protocol_yield_fee: &BigUint,
        amp: &BigUint,
        fee: &BigUint,
        amount: &BigUint,
        index_in: usize,
        index_out: usize,
        given_out: bool,
    ) -> Result<Swap, String> {
        if index_in >= balances.len()
            || index_out >= balances.len()
            || index_in == index_out
            || (index_in != bpt && index_out != bpt)
        {
            return Err("BALANCER_COMPOSABLE_INDEX".into());
        };
        let sv = supply_view(
            balances,
            scales,
            bpt,
            rates,
            policy,
            pool_wide,
            total,
            last_amp,
            last_inv,
            protocol_fee,
            protocol_yield_fee,
        )?;
        if sv.actual.is_zero() {
            return Err("BALANCER_COMPOSABLE_SUPPLY".into());
        };
        let to_bpt = index_out == bpt;
        let token = if to_bpt { index_in } else { index_out };
        let index = token - usize::from(token > bpt);
        let underlying = (0..balances.len())
            .filter(|&i| i != bpt)
            .collect::<Vec<_>>();
        let raw = underlying
            .iter()
            .map(|&i| balances[i].clone())
            .collect::<Vec<_>>();
        let fs = underlying
            .iter()
            .map(|&i| scales[i].clone())
            .collect::<Vec<_>>();
        validate(&raw, amp, &fs, fee, amount)?;
        let mut b = raw
            .iter()
            .zip(&fs)
            .map(|(x, s)| md(x, s))
            .collect::<Result<Vec<_>, _>>()?;
        let before = if amp == last_amp {
            sv.invariant
        } else {
            invariant(amp, &b)?
        };
        let (amount_in, amount_out, delta) = if !given_out {
            let known = md(amount, &scales[index_in])?;
            let calc = bpt_given_in(&b, amp, fee, &known, &sv.actual, &before, index, to_bpt)?;
            let out = dd(&calc, &scales[index_out])?;
            let delta = if to_bpt { known } else { calc };
            (amount.clone(), out, delta)
        } else {
            if amount > &balances[index_out] {
                return Err("INSUFFICIENT_LIQUIDITY".into());
            };
            let known = md(amount, &scales[index_out])?;
            let calc = bpt_given_out(&b, amp, fee, &known, &sv.actual, &before, index, to_bpt)?;
            let inp = du(&calc, &scales[index_in])?;
            let delta = if to_bpt { calc } else { known };
            (inp, amount.clone(), delta)
        };
        if amount_in.is_zero() || amount_out.is_zero() {
            return Err("INSUFFICIENT_OUTPUT".into());
        };
        let mut next = balances.to_vec();
        next[index_in] = add(&next[index_in], &amount_in)?;
        next[index_out] = sub(&next[index_out], &amount_out)?;
        if next[index_in].bits() > 112 {
            return Err("BALANCER_COMPOSABLE_UINT112".into());
        };
        if to_bpt {
            b[index] = add(&b[index], &delta)?
        } else {
            b[index] = sub(&b[index], &delta)?
        };
        let supply_before = if to_bpt {
            add(&sv.actual, &amount_out)?
        } else {
            sub(&sv.actual, &amount_in)?
        };
        let after = invariant(amp, &b)?;
        let ratio = dd(&supply_before, &sv.actual)?;
        let feeless = md(&before, &ratio)?;
        let p_after = if after > feeless {
            let growth = sub(&after, &feeless)?;
            let own = down(&mul(&growth, protocol_fee)?, &after)?;
            protocol_bpt(&supply_before, &own)?
        } else {
            BigUint::zero()
        };
        let next_total = add(&add(total, &sv.pending)?, &p_after)?;
        let next_rates = rates
            .iter()
            .map(|x| {
                x.as_ref().map(|r| Rate {
                    old: r.current.clone(),
                    current: r.current.clone(),
                })
            })
            .collect();
        Ok(Swap {
            amount_in,
            amount_out,
            next,
            total: next_total,
            actual: add(&supply_before, &p_after)?,
            before_fee: sv.pending,
            after_fee: p_after,
            last_inv: after,
            last_amp: amp.clone(),
            rates: next_rates,
        })
    }
}

fn n(v: &Value) -> BigUint {
    v.as_str().unwrap().parse().unwrap()
}
fn vals(v: &Value) -> Vec<BigUint> {
    v.as_array().unwrap().iter().map(n).collect()
}
fn ix(v: &Value) -> usize {
    v.as_u64().unwrap() as usize
}
fn prod_result<T>(r: Result<T, xone_domain::Error>) -> Result<T, String> {
    r.map_err(|e| e.0)
}

#[test]
fn reference_matches_all_pinned_json_fixtures_before_random_testing() {
    let d: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/balancer-composable-math.json"
    ))
    .unwrap();
    let mut regular_ok = 0;
    let mut regular_err = 0;
    for c in d["regular"].as_array().unwrap() {
        let b = vals(&c["balances"]);
        let a = n(&c["amplification"]);
        let s = vals(&c["scales"]);
        let f = n(&c["fee"]);
        let input = n(&c["input"]);
        let rr = reference::exact_in(
            &b,
            &a,
            &s,
            &f,
            &input,
            ix(&c["index_in"]),
            ix(&c["index_out"]),
            ix(&c["bpt_index"]),
        );
        let pr = prod::quote_exact_in(
            &b,
            &a,
            &s,
            &f,
            &input,
            ix(&c["index_in"]),
            ix(&c["index_out"]),
            ix(&c["bpt_index"]),
        );
        match (rr, pr) {
            (Ok(x), Ok(y)) => {
                assert_eq!(x.out, y.amount_out);
                assert_eq!(x.next, y.next_balances);
                regular_ok += 1
            }
            (Err(r), Err(p)) => {
                assert_eq!(r, p.0);
                regular_err += 1
            }
            (x, y) => panic!("fixture regular mismatch {x:?} {y:?}"),
        }
    }
    assert!(
        regular_ok > 200 && regular_err > 100,
        "regular {regular_ok}/{regular_err}"
    );
    let mut bpt_ok = 0;
    let mut bpt_err = 0;
    for c in d["bpt"].as_array().unwrap() {
        let b = vals(&c["balances"]);
        let a = n(&c["amplification"]);
        let s = vals(&c["scales"]);
        let f = n(&c["fee"]);
        let input = n(&c["input"]);
        let supply = n(&c["actual_supply_after_fees"]);
        let i = ix(&c["token_index"]);
        let join = c["token_to_bpt"].as_bool().unwrap();
        let rr = reference::bpt_exact_in(&b, &a, &s, &f, &input, &supply, i, join);
        let pr = prod::quote_bpt_exact_in_after_fees(&b, &a, &s, &f, &input, &supply, i, join);
        match (rr, pr) {
            (Ok(x), Ok(y)) => {
                assert_eq!(x.out, y.amount_out);
                assert_eq!(x.next, y.next_underlying_balances);
                assert_eq!(x.supply, y.next_actual_supply);
                bpt_ok += 1
            }
            (Err(r), Err(p)) => {
                assert_eq!(r, p.0);
                bpt_err += 1
            }
            (x, y) => panic!("fixture bpt mismatch {x:?} {y:?}"),
        }
    }
    assert!(bpt_ok > 100 && bpt_err > 100, "bpt {bpt_ok}/{bpt_err}");
    for seq in d["sequences"].as_array().unwrap() {
        let mut balances = vals(&seq["balances"]);
        let amp = n(&seq["amplification"]);
        let scales = vals(&seq["scales"]);
        let fee = n(&seq["fee"]);
        let bpt = ix(&seq["bpt_index"]);
        for step in seq["steps"].as_array().unwrap() {
            let input = n(&step["input"]);
            let i = ix(&step["index_in"]);
            let j = ix(&step["index_out"]);
            let rr =
                reference::exact_in(&balances, &amp, &scales, &fee, &input, i, j, bpt).unwrap();
            let pp =
                prod::quote_exact_in(&balances, &amp, &scales, &fee, &input, i, j, bpt).unwrap();
            assert_eq!(rr.out, pp.amount_out);
            assert_eq!(rr.next, pp.next_balances);
            assert_eq!(rr.out, n(&step["expected"]["amount_out"]));
            balances = pp.next_balances;
        }
    }
    for seq in d["bpt_sequences"].as_array().unwrap() {
        let mut balances = vals(&seq["balances"]);
        let mut supply = n(&seq["actual_supply_after_fees"]);
        let amp = n(&seq["amplification"]);
        let scales = vals(&seq["scales"]);
        let fee = n(&seq["fee"]);
        for step in seq["steps"].as_array().unwrap() {
            let input = n(&step["input"]);
            let index = ix(&step["token_index"]);
            let join = step["token_to_bpt"].as_bool().unwrap();
            let rr = reference::bpt_exact_in(
                &balances, &amp, &scales, &fee, &input, &supply, index, join,
            )
            .unwrap();
            let pp = prod::quote_bpt_exact_in_after_fees(
                &balances, &amp, &scales, &fee, &input, &supply, index, join,
            )
            .unwrap();
            assert_eq!(rr.out, pp.amount_out);
            assert_eq!(rr.next, pp.next_underlying_balances);
            assert_eq!(rr.supply, pp.next_actual_supply);
            assert_eq!(rr.out, n(&step["expected"]["amount_out"]));
            assert_eq!(rr.supply, n(&step["expected"]["next_actual_supply"]));
            balances = pp.next_underlying_balances;
            supply = pp.next_actual_supply;
        }
    }
    let admitted: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/balancer-composable-admitted.json"
    ))
    .unwrap();
    for c in admitted["regular"].as_array().unwrap() {
        let b = vals(&c["balances"]);
        let a = n(&c["amplification"]);
        let s = vals(&c["scales"]);
        let f = n(&c["fee"]);
        let input = n(&c["input"]);
        let i = ix(&c["index_in"]);
        let j = ix(&c["index_out"]);
        let k = ix(&c["bpt_index"]);
        let rr = reference::exact_in(&b, &a, &s, &f, &input, i, j, k).unwrap();
        let pp = prod::quote_exact_in(&b, &a, &s, &f, &input, i, j, k).unwrap();
        assert_eq!(rr.out, pp.amount_out);
        assert_eq!(rr.next, pp.next_balances);
    }
}

#[derive(Clone)]
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }
    fn range(&mut self, n: usize) -> usize {
        (self.next() as usize) % n
    }
    fn coin_rate(&mut self, bucket: usize) -> BigUint {
        match bucket % 4 {
            0 => BigUint::from(500_000_000_000_000_000u64 + self.next() % 400_000_000_000_000_000),
            1 => {
                BigUint::from(1_000_000_000_000_000_001u64 + self.next() % 999_999_999_999_999_999)
            }
            2 => BigUint::from(1_000_000_000_000_000_000u64),
            _ => {
                BigUint::from(1_500_000_000_000_000_000u64 + self.next() % 500_000_000_000_000_000)
            }
        }
    }
    fn fee(&mut self) -> (BigUint, usize) {
        match self.range(5) {
            0 => (BigUint::zero(), 0),
            1 => (BigUint::one(), 1),
            2 => (
                BigUint::from(1_000_000_000_000u64 + self.next() % 99_000_000_000_000_000),
                2,
            ),
            3 => (
                BigUint::from(100_000_000_000_000_000u64 + self.next() % 900_000_000_000_000_000),
                3,
            ),
            _ => (BigUint::from(ONE), 4),
        }
    }
}

fn random_state(r: &mut Rng) -> (Vec<BigUint>, Vec<BigUint>, BigUint, BigUint, usize) {
    let len = 3 + r.range(4);
    let bpt = r.range(len);
    let mut b = Vec::new();
    let mut s = Vec::new();
    for i in 0..len {
        if i == bpt {
            let bpt_balance = if r.range(5) == 0 {
                BigUint::zero()
            } else {
                BigUint::from(1u64 + r.next() % 1_000_000)
                    * BigUint::from(10u32).pow(12 + r.range(12) as u32)
            };
            b.push(bpt_balance);
            s.push(BigUint::from(ONE))
        } else {
            let decimals = r.range(19) as u32;
            let decimal_scale = BigUint::from(10u32).pow(36 - decimals);
            let rate_seed = r.range(7);
            let rate = r.coin_rate(i + rate_seed);
            let scale = &decimal_scale * &rate / BigUint::from(ONE);
            let exponent = 6 + r.range(25) as u32;
            let mut target =
                BigUint::from(1u64 + r.next() % 1_000_000) * BigUint::from(10u32).pow(exponent);
            if r.range(4) == 0 && i != bpt {
                target = if i % 2 == 0 {
                    BigUint::from(10u32).pow(30)
                } else {
                    BigUint::from(10u32).pow(6)
                };
            }
            let raw = ((&target * BigUint::from(ONE)) + &scale - 1u8) / &scale;
            b.push(raw.max(BigUint::one()));
            s.push(scale.max(BigUint::one()))
        }
    }
    let a = BigUint::from(1000 + r.range(4_999_001));
    let (f, _) = r.fee();
    (b, s, a, f, bpt)
}

fn scaled_balance(balance: &BigUint, scale: &BigUint) -> BigUint {
    balance * scale / BigUint::from(ONE)
}

fn relative_amount(r: &mut Rng, reserve: &BigUint) -> BigUint {
    match r.range(16) {
        0 => BigUint::one(),
        1 => (reserve / BigUint::from(1_000_000_000_000u64)).max(BigUint::one()),
        2..=5 => (reserve / BigUint::from(10u32).pow((2 + r.range(8)) as u32)).max(BigUint::one()),
        6..=12 => (reserve / BigUint::from(100u32) * BigUint::from(1 + r.range(40) as u32))
            .max(BigUint::one()),
        _ => (reserve / 2u8).max(BigUint::one()),
    }
}

#[test]
fn random_regular_exact_in_and_exact_out_have_200_independent_samples_each() {
    let mut r = Rng(0x5eeda11ce);
    let (mut ei, mut eo) = (0, 0);
    let mut fee_classes = [[0usize; 3]; 2];
    let mut error_counts = [BTreeMap::<String, usize>::new(), BTreeMap::new()];
    let mut imbalanced = [0usize; 2];
    let mut large_amount = [0usize; 2];
    while ei < 200 || eo < 200 {
        let (b, s, a, f, bpt) = random_state(&mut r);
        let under = (0..b.len()).filter(|&i| i != bpt).collect::<Vec<_>>();
        let i_pos = r.range(under.len());
        let i = under[i_pos];
        let j = under[(i_pos + 1 + r.range(under.len() - 1)) % under.len()];
        let input = relative_amount(&mut r, &b[i]);
        let scaled = under
            .iter()
            .map(|&k| scaled_balance(&b[k], &s[k]))
            .collect::<Vec<_>>();
        let min_scaled = scaled.iter().min().unwrap();
        let max_scaled = scaled.iter().max().unwrap();
        let fee_class = if f.is_zero() {
            0
        } else if f == BigUint::one() {
            1
        } else {
            2
        };
        if ei < 200 {
            let rr = reference::exact_in(&b, &a, &s, &f, &input, i, j, bpt);
            let pr = prod_result(prod::quote_exact_in(&b, &a, &s, &f, &input, i, j, bpt));
            match (rr, pr) {
                (Ok(rr), Ok(pr)) => {
                    fee_classes[0][fee_class] += 1;
                    if max_scaled >= &(min_scaled * 1_000u32) {
                        imbalanced[0] += 1;
                    }
                    if input.clone() * 100u32 >= b[i] {
                        large_amount[0] += 1;
                    }
                    assert_eq!(rr.out, pr.amount_out);
                    assert_eq!(rr.next, pr.next_balances);
                    ei += 1;
                }
                (Err(r), Err(p)) => {
                    assert_eq!(r, p);
                    *error_counts[0].entry(r).or_default() += 1;
                }
                (r, p) => panic!("regular exact-in disagreement {r:?} {p:?}"),
            }
        }
        if eo < 200 {
            let target = relative_amount(&mut r, &b[j]).max((&b[j] / 1000u16).max(BigUint::one()));
            let rr = reference::exact_out(&b, &a, &s, &f, &target, i, j, bpt);
            let pr = prod_result(prod::quote_exact_out(&b, &a, &s, &f, &target, i, j, bpt));
            match (rr, pr) {
                (Ok(rr), Ok(pr)) => {
                    fee_classes[1][fee_class] += 1;
                    if max_scaled >= &(min_scaled * 1_000u32) {
                        imbalanced[1] += 1;
                    }
                    if target.clone() * 100u32 >= b[j] {
                        large_amount[1] += 1;
                    }
                    assert_eq!((rr.out, rr.next), (pr.amount_in, pr.next_balances));
                    eo += 1;
                }
                (Err(r), Err(p)) => {
                    assert_eq!(r, p);
                    *error_counts[1].entry(r).or_default() += 1;
                }
                (r, p) => panic!("regular exact-out disagreement {r:?} {p:?}"),
            }
        }
    }
    assert_eq!((ei, eo), (200, 200));
    println!("regular success exact_in={ei} exact_out={eo} fee_classes_by_entry={fee_classes:?} imbalance_ge_1000_by_entry={imbalanced:?} amount_ge_1pct_by_entry={large_amount:?} errors_by_entry={error_counts:?}");
    assert!(
        fee_classes.iter().flatten().all(|x| *x >= 20),
        "fee classes {fee_classes:?}"
    );
    assert!(
        imbalanced.iter().all(|x| *x >= 50),
        "imbalance count {imbalanced:?}"
    );
    assert!(
        large_amount.iter().all(|x| *x >= 50),
        "large amount count {large_amount:?}"
    );
}

#[test]
fn random_bpt_join_and_exit_have_200_samples_each() {
    let mut r = Rng(0xb9a55eed_u64);
    let (mut joins, mut exits) = (0, 0);
    let mut fee_classes = [[0usize; 3]; 2];
    let mut error_counts = [BTreeMap::<String, usize>::new(), BTreeMap::new()];
    let mut imbalanced = [0usize; 2];
    let mut large_amount = [0usize; 2];
    while joins < 200 || exits < 200 {
        let (b, s, a, f, bpt) = random_state(&mut r);
        let raw = (0..b.len())
            .filter(|&i| i != bpt)
            .map(|i| b[i].clone())
            .collect::<Vec<_>>();
        let sc = (0..s.len())
            .filter(|&i| i != bpt)
            .map(|i| s[i].clone())
            .collect::<Vec<_>>();
        let i = r.range(raw.len());
        let input = relative_amount(&mut r, &raw[i]);
        let supply = raw.iter().fold(BigUint::zero(), |x, y| x + y);
        let scaled = raw
            .iter()
            .zip(&sc)
            .map(|(x, z)| scaled_balance(x, z))
            .collect::<Vec<_>>();
        let fee_class = if f.is_zero() {
            0
        } else if f == BigUint::one() {
            1
        } else {
            2
        };
        if joins < 200 {
            let rr = reference::bpt_exact_in(&raw, &a, &sc, &f, &input, &supply, i, true);
            let pr = prod_result(prod::quote_bpt_exact_in_after_fees(
                &raw, &a, &sc, &f, &input, &supply, i, true,
            ));
            match (rr, pr) {
                (Ok(rr), Ok(pr)) => {
                    fee_classes[0][fee_class] += 1;
                    if scaled.iter().max().unwrap() >= &(scaled.iter().min().unwrap() * 1_000u32) {
                        imbalanced[0] += 1;
                    }
                    if input.clone() * 100u32 >= raw[i] {
                        large_amount[0] += 1;
                    }
                    assert_eq!(
                        (rr.out, rr.next, rr.supply),
                        (
                            pr.amount_out,
                            pr.next_underlying_balances,
                            pr.next_actual_supply
                        )
                    );
                    joins += 1;
                }
                (Err(r), Err(p)) => {
                    assert_eq!(r, p);
                    *error_counts[0].entry(r).or_default() += 1;
                }
                (r, p) => panic!("BPT join disagreement {r:?} {p:?}"),
            }
        }
        if exits < 200 && input < supply {
            let rr = reference::bpt_exact_in(&raw, &a, &sc, &f, &input, &supply, i, false);
            let pr = prod_result(prod::quote_bpt_exact_in_after_fees(
                &raw, &a, &sc, &f, &input, &supply, i, false,
            ));
            match (rr, pr) {
                (Ok(rr), Ok(pr)) => {
                    fee_classes[1][fee_class] += 1;
                    if scaled.iter().max().unwrap() >= &(scaled.iter().min().unwrap() * 1_000u32) {
                        imbalanced[1] += 1;
                    }
                    if input.clone() * 100u32 >= raw[i] {
                        large_amount[1] += 1;
                    }
                    assert_eq!(
                        (rr.out, rr.next, rr.supply),
                        (
                            pr.amount_out,
                            pr.next_underlying_balances,
                            pr.next_actual_supply
                        )
                    );
                    exits += 1;
                }
                (Err(r), Err(p)) => {
                    assert_eq!(r, p);
                    *error_counts[1].entry(r).or_default() += 1;
                }
                (r, p) => panic!("BPT exit disagreement {r:?} {p:?}"),
            }
        }
    }
    assert_eq!((joins, exits), (200, 200));
    println!("BPT success joins={joins} exits={exits} fee_classes_by_entry={fee_classes:?} imbalance_ge_1000_by_entry={imbalanced:?} amount_ge_1pct_by_entry={large_amount:?} errors_by_entry={error_counts:?}");
    assert!(
        fee_classes.iter().flatten().all(|x| *x >= 20),
        "BPT fee classes {fee_classes:?}"
    );
    assert!(
        imbalanced.iter().all(|x| *x >= 50),
        "BPT imbalance count {imbalanced:?}"
    );
    assert!(
        large_amount.iter().all(|x| *x >= 50),
        "BPT large amount count {large_amount:?}"
    );
}

#[test]
fn invalid_categories_return_the_same_error_code() {
    let b = vec![
        BigUint::from(10u64).pow(24),
        BigUint::from(10u64).pow(18),
        BigUint::from(10u64).pow(24),
    ];
    let s = vec![BigUint::from(ONE); 3];
    let a = BigUint::from(100_000u32);
    let f = BigUint::zero();
    let cases = [
        (BigUint::zero(), "ZERO_INPUT"),
        (BigUint::from(1u64) << 112, "BALANCER_COMPOSABLE_UINT112"),
        (BigUint::from(1u64) << 256, "BALANCER_COMPOSABLE_UINT256"),
    ];
    for (input, code) in cases {
        let rr = reference::exact_in(&b, &a, &s, &f, &input, 0, 2, 1);
        let pr = prod::quote_exact_in(&b, &a, &s, &f, &input, 0, 2, 1);
        assert_eq!(rr, Err(code.to_owned()));
        assert_eq!(pr.unwrap_err().0, code);
    }
    for k in 0..10 {
        let mut bad = s.clone();
        let (value, code) = if k % 2 == 0 {
            (BigUint::zero(), "BALANCER_COMPOSABLE_SCALE")
        } else {
            (BigUint::from(1u64) << 256, "BALANCER_COMPOSABLE_UINT256")
        };
        bad[2] = value;
        let rr = reference::exact_in(&b, &a, &bad, &f, &BigUint::from(1u64), 0, 2, 1);
        let pr = prod::quote_exact_in(&b, &a, &bad, &f, &BigUint::from(1u64), 0, 2, 1);
        assert_eq!(rr, Err(code.to_owned()));
        assert_eq!(pr.unwrap_err().0, code);
    }
}

fn valid_amount(r: &mut Rng) -> BigUint {
    BigUint::from(1u64 + r.next() % 10_000) * BigUint::from(10u32).pow(6 + r.range(19) as u32)
}

fn prod_cache_tuple(
    caches: &[Option<prod::TokenRateCache>],
) -> Vec<Option<(BigUint, BigUint, u32, u32)>> {
    caches
        .iter()
        .map(|cache| {
            cache.as_ref().map(|c| {
                (
                    c.rate.current.clone(),
                    c.rate.old.clone(),
                    c.duration,
                    c.expires,
                )
            })
        })
        .collect()
}

fn ref_cache_tuple(
    caches: &[Option<reference::Cache>],
) -> Vec<Option<(BigUint, BigUint, u32, u32)>> {
    caches
        .iter()
        .map(|cache| {
            cache.as_ref().map(|c| {
                (
                    c.rate.current.clone(),
                    c.rate.old.clone(),
                    c.duration,
                    c.expires,
                )
            })
        })
        .collect()
}

fn assert_swap_matches_with_state(
    balances: &[BigUint],
    scales: &[BigUint],
    bpt: usize,
    total: &BigUint,
    last_amp: &BigUint,
    last_inv: &BigUint,
    protocol_fee: &BigUint,
    amp: &BigUint,
    fee: &BigUint,
    amount: &BigUint,
    index_in: usize,
    index_out: usize,
    given_out: bool,
    rates_ref: &[Option<reference::Rate>],
    rates_prod: &[Option<prod::CachedRate>],
    policy: &[bool],
    pool_wide: bool,
    protocol_yield_fee: &BigUint,
) -> Result<prod::BptSwapQuote, String> {
    let reference = reference::swap(
        balances,
        scales,
        bpt,
        &rates_ref,
        &policy,
        pool_wide,
        total,
        last_amp,
        last_inv,
        protocol_fee,
        protocol_yield_fee,
        amp,
        fee,
        amount,
        index_in,
        index_out,
        given_out,
    );
    let input = prod::SupplyInput {
        balances,
        scales,
        bpt_index: bpt,
        rates: &rates_prod,
        yield_fee_policy: if pool_wide {
            prod::YieldFeePolicy::PoolWide { exempt: policy[0] }
        } else {
            prod::YieldFeePolicy::PerToken(policy)
        },
        total_supply: total,
        last_join_exit_amp: last_amp,
        last_post_join_exit_invariant: last_inv,
        protocol_swap_fee: protocol_fee,
        protocol_yield_fee,
    };
    let actual = prod::quote_bpt_swap(
        &input,
        amp,
        fee,
        amount,
        index_in,
        index_out,
        if given_out {
            prod::BptSwapKind::GivenOut
        } else {
            prod::BptSwapKind::GivenIn
        },
    );
    match (reference, actual) {
        (Ok(r), Ok(p)) => {
            assert_eq!(r.amount_in, p.amount_in);
            assert_eq!(r.amount_out, p.amount_out);
            assert_eq!(r.next, p.next_balances);
            assert_eq!(r.total, p.next_total_supply);
            assert_eq!(r.actual, p.next_actual_supply_after_mint);
            assert_eq!(r.before_fee, p.protocol_bpt_before_swap);
            assert_eq!(r.after_fee, p.protocol_bpt_after_swap);
            assert_eq!(r.last_inv, p.last_join_exit_invariant);
            assert_eq!(r.last_amp, p.last_join_exit_amp);
            assert_eq!(
                r.rates
                    .iter()
                    .map(|x| x.as_ref().map(|v| (v.current.clone(), v.old.clone())))
                    .collect::<Vec<_>>(),
                p.next_rates
                    .iter()
                    .map(|x| x.as_ref().map(|v| (v.current.clone(), v.old.clone())))
                    .collect::<Vec<_>>()
            );
            Ok(p)
        }
        (Err(r), Err(p)) => {
            assert_eq!(r, p.0);
            Err(r)
        }
        (r, p) => panic!("BPT swap reference/production disagreement {r:?} {p:?}"),
    }
}

#[test]
fn supply_view_and_refresh_match_all_fields_for_200_states() {
    let mut rng = Rng(0x51de_5eed);
    let mut supply_samples = 0;
    let mut refresh_samples = 0;
    let mut relation_counts = [0usize; 3];
    let mut policy_counts = [0usize; 3];
    let mut pending_nonzero = 0usize;
    let mut protocol_fee_classes = [0usize; 3];
    let mut expiry_counts = [0usize; 3];
    while supply_samples < 200 || refresh_samples < 200 {
        let len = 3 + rng.range(4);
        let bpt = rng.range(len);
        let mut balances = Vec::with_capacity(len);
        let mut scales = Vec::with_capacity(len);
        let mut rates_ref = Vec::with_capacity(len);
        let mut rates_prod = Vec::with_capacity(len);
        let mut exempt = vec![false; len];
        for i in 0..len {
            if i == bpt {
                balances.push(if rng.range(5) == 0 {
                    BigUint::zero()
                } else {
                    BigUint::from(1u64 + rng.next() % 1_000_000)
                        * BigUint::from(10u32).pow(12 + rng.range(12) as u32)
                });
                scales.push(BigUint::from(ONE));
                rates_ref.push(None);
                rates_prod.push(None);
            } else {
                let decimals = rng.range(19) as u32;
                let decimal_scale = BigUint::from(10u32).pow(36 - decimals);
                let has_rate = rng.range(3) != 0;
                if has_rate {
                    let current = rng.coin_rate(i + supply_samples);
                    let old = rng.coin_rate(i + supply_samples + 3);
                    let scale = &decimal_scale * &current / BigUint::from(ONE);
                    let target =
                        BigUint::from(1u64 + rng.next() % 100) * BigUint::from(10u32).pow(20);
                    balances.push(
                        (((&target * BigUint::from(ONE)) + &scale - 1u8) / &scale)
                            .max(BigUint::one()),
                    );
                    scales.push(scale.max(BigUint::one()));
                    rates_ref.push(Some(reference::Rate {
                        current: current.clone(),
                        old: old.clone(),
                    }));
                    rates_prod.push(Some(prod::CachedRate { current, old }));
                    exempt[i] = rng.range(2) == 0;
                } else {
                    let scale = decimal_scale;
                    let target =
                        BigUint::from(1u64 + rng.next() % 100) * BigUint::from(10u32).pow(20);
                    balances.push(
                        (((&target * BigUint::from(ONE)) + &scale - 1u8) / &scale)
                            .max(BigUint::one()),
                    );
                    scales.push(scale);
                    rates_ref.push(None);
                    rates_prod.push(None);
                    exempt[i] = false;
                }
            }
        }
        let amp = BigUint::from(1_000u32 + rng.range(499_001) as u32);
        let policy_kind = supply_samples % 3;
        let pool_wide = policy_kind != 2;
        let relation = supply_samples % 3;
        let current_scaled = (0..len)
            .filter(|&i| i != bpt)
            .map(|i| scaled_balance(&balances[i], &scales[i]))
            .collect::<Vec<_>>();
        let prior_scaled = current_scaled
            .iter()
            .map(|x| match relation {
                0 => x / 2u8,
                1 => x.clone(),
                _ => x * 2u8,
            })
            .map(|x| x.max(BigUint::one()))
            .collect::<Vec<_>>();
        let last_amp = if relation == 1 {
            amp.clone()
        } else {
            BigUint::from(1_000u32 + rng.range(499_001) as u32)
        };
        let last_inv = reference::invariant(&last_amp, &prior_scaled).unwrap();
        let current_inv = reference::invariant(&amp, &current_scaled).unwrap();
        let actual_relation = if current_inv > last_inv {
            0
        } else if current_inv == last_inv {
            1
        } else {
            2
        };
        relation_counts[actual_relation] += 1;
        policy_counts[policy_kind] += 1;
        if pool_wide {
            exempt[0] = policy_kind == 0;
        }
        let total = &current_inv + &balances[bpt] + valid_amount(&mut rng);
        let fee_class = (supply_samples / 3) % 3;
        let swap_fee = match fee_class {
            0 => (BigUint::zero(), 0),
            1 => (
                BigUint::from(1_000_000_000_000u64 + rng.next() % 99_000_000_000_000_000),
                1,
            ),
            _ => (BigUint::from(ONE), 2),
        }
        .0;
        let yield_fee = match fee_class {
            0 => BigUint::zero(),
            1 => BigUint::from(1_000_000_000_000u64 + rng.next() % 99_000_000_000_000_000),
            _ => BigUint::from(ONE),
        };
        protocol_fee_classes[fee_class] += 1;
        let last_inv = last_inv;
        if supply_samples < 200 {
            let rr = reference::supply_view(
                &balances, &scales, bpt, &rates_ref, &exempt, pool_wide, &total, &amp, &last_inv,
                &swap_fee, &yield_fee,
            );
            let rr = rr.unwrap();
            let input = prod::SupplyInput {
                balances: &balances,
                scales: &scales,
                bpt_index: bpt,
                rates: &rates_prod,
                yield_fee_policy: if pool_wide {
                    prod::YieldFeePolicy::PoolWide {
                        exempt: policy_kind == 0,
                    }
                } else {
                    prod::YieldFeePolicy::PerToken(&exempt)
                },
                total_supply: &total,
                last_join_exit_amp: &amp,
                last_post_join_exit_invariant: &last_inv,
                protocol_swap_fee: &swap_fee,
                protocol_yield_fee: &yield_fee,
            };
            let pp = prod::supply_view(&input).unwrap();
            assert_eq!(rr.virtual_supply, pp.virtual_supply);
            assert_eq!(rr.pending, pp.pending_protocol_bpt);
            assert_eq!(rr.actual, pp.actual_supply);
            assert_eq!(rr.invariant, pp.invariant_at_last_join_exit_amp);
            if rr.pending != BigUint::zero() {
                pending_nonzero += 1;
            }
            supply_samples += 1;
        }
        if refresh_samples < 200 {
            let timestamp = 1_000 + rng.next() % 10_000;
            let refresh_scales = (0..len)
                .map(|i| {
                    if i == bpt {
                        BigUint::from(ONE)
                    } else {
                        let decimals = 6 + rng.range(13) as u32;
                        BigUint::from(10u32).pow(36 - decimals)
                    }
                })
                .collect::<Vec<_>>();
            let mut cref = Vec::with_capacity(len);
            let mut cprod = Vec::with_capacity(len);
            let mut providers = Vec::with_capacity(len);
            for i in 0..len {
                if i == bpt {
                    cref.push(None);
                    cprod.push(None);
                    providers.push(BigUint::from(ONE));
                } else {
                    let current = BigUint::from(ONE) + BigUint::from(rng.next() % 1_000_000);
                    let old = BigUint::from(ONE) + BigUint::from(rng.next() % 1_000_000);
                    let duration = (rng.next() % 100) as u32;
                    let expiry_class = refresh_samples % 3;
                    expiry_counts[expiry_class] += 1;
                    let expires = match expiry_class {
                        0 => timestamp as u32 - 1,
                        1 => timestamp as u32,
                        _ => timestamp as u32 + 1,
                    };
                    cref.push(Some(reference::Cache {
                        rate: reference::Rate {
                            current: current.clone(),
                            old: old.clone(),
                        },
                        duration,
                        expires,
                    }));
                    cprod.push(Some(prod::TokenRateCache {
                        rate: prod::CachedRate { current, old },
                        duration,
                        expires,
                    }));
                    providers.push(BigUint::from(ONE) + BigUint::from(rng.next() % 1_000_000));
                }
            }
            let rr =
                reference::refresh(&refresh_scales, &cref, bpt, timestamp, &providers).unwrap();
            let pp =
                prod::refresh_token_rate_caches(&refresh_scales, &cprod, bpt, timestamp, |i| {
                    Ok(providers[i].clone())
                })
                .unwrap();
            assert_eq!(ref_cache_tuple(&rr.0), prod_cache_tuple(&pp.0));
            assert_eq!(rr.1, pp.1);
            refresh_samples += 1;
        }
    }
    assert_eq!(supply_samples, 200);
    assert_eq!(refresh_samples, 200);
    println!("supply counts samples={supply_samples} refresh={refresh_samples} relation_gt_eq_lt={relation_counts:?} policy_poolwide_true_false_per_token={policy_counts:?} protocol_fee_classes={protocol_fee_classes:?} expiry_timestamp_minus_equal_plus={expiry_counts:?} pending_nonzero={pending_nonzero}");
    assert!(
        relation_counts.iter().all(|x| *x >= 30),
        "relation counts {relation_counts:?}"
    );
    assert!(
        policy_counts.iter().all(|x| *x >= 50),
        "policy counts {policy_counts:?}"
    );
    assert!(pending_nonzero >= 50, "pending nonzero {pending_nonzero}");
    assert!(
        protocol_fee_classes.iter().all(|x| *x >= 50),
        "protocol fee classes {protocol_fee_classes:?}"
    );
    assert!(
        expiry_counts.iter().all(|x| *x >= 20),
        "expiry counts {expiry_counts:?}"
    );
}

#[test]
fn refresh_expiry_overflow_returns_the_exact_error_code_ten_times() {
    let mut r = Rng(0xe9c0_ffee);
    let mut errors = 0;
    for _ in 0..10 {
        let scales = vec![BigUint::from(ONE), BigUint::from(ONE), BigUint::from(ONE)];
        let timestamp = u32::MAX as u64 - 1;
        let caches_ref = vec![
            None,
            Some(reference::Cache {
                rate: reference::Rate {
                    current: BigUint::from(ONE),
                    old: BigUint::from(ONE),
                },
                duration: 10 + r.range(100) as u32,
                expires: u32::MAX - 2,
            }),
            None,
        ];
        let caches_prod = vec![
            None,
            Some(prod::TokenRateCache {
                rate: prod::CachedRate {
                    current: BigUint::from(ONE),
                    old: BigUint::from(ONE),
                },
                duration: caches_ref[1].as_ref().unwrap().duration,
                expires: u32::MAX - 2,
            }),
            None,
        ];
        let providers = vec![
            BigUint::from(ONE),
            BigUint::from(ONE) + BigUint::from(r.next() % 1000),
            BigUint::from(ONE),
        ];
        let rr = reference::refresh(&scales, &caches_ref, 0, timestamp, &providers);
        let pp = prod::refresh_token_rate_caches(&scales, &caches_prod, 0, timestamp, |i| {
            Ok(providers[i].clone())
        });
        assert_eq!(rr, Err("BALANCER_COMPOSABLE_CACHE_EXPIRY".into()));
        assert_eq!(pp.unwrap_err().0, "BALANCER_COMPOSABLE_CACHE_EXPIRY");
        errors += 1;
    }
    println!("expiry overflow errors={errors}");
    assert_eq!(errors, 10);
}

#[test]
fn exact_out_maximum_minus_one_maximum_plus_one_have_exact_codes_twenty_times() {
    let mut r = Rng(0x0a70_b00d_u64);
    let mut minus_success = 0;
    let mut maximum_success = 0;
    let mut plus_errors = BTreeMap::<String, usize>::new();
    while maximum_success < 20 {
        let (b, s, a, _, bpt) = random_state(&mut r);
        let under = (0..b.len()).filter(|&i| i != bpt).collect::<Vec<_>>();
        let i_pos = r.range(under.len());
        let i = under[i_pos];
        let j = under[(i_pos + 1 + r.range(under.len() - 1)) % under.len()];
        let fee = if r.range(4) == 0 {
            BigUint::zero()
        } else {
            BigUint::from(1_000_000_000_000u64 + r.next() % 99_000_000_000_000_000)
        };
        let mut lo = BigUint::one();
        let mut hi = &b[j] - 1u8;
        let mut best = BigUint::zero();
        while lo <= hi {
            let mid = (&lo + &hi) / 2u8;
            let rr = reference::exact_out(&b, &a, &s, &fee, &mid, i, j, bpt);
            if rr.is_ok() {
                best = mid.clone();
                lo = mid + 1u8;
            } else if mid.is_zero() {
                break;
            } else {
                hi = mid - 1u8;
            }
        }
        if best > BigUint::one() {
            let target_minus = best.clone() - 1u8;
            let target_max = best.clone();
            let target_plus = best.clone() + 1u8;
            let rr_minus = reference::exact_out(&b, &a, &s, &fee, &target_minus, i, j, bpt);
            let pp_minus = prod_result(prod::quote_exact_out(
                &b,
                &a,
                &s,
                &fee,
                &target_minus,
                i,
                j,
                bpt,
            ));
            match (rr_minus, pp_minus) {
                (Ok(rr), Ok(pp)) => {
                    assert_eq!((rr.out, rr.next), (pp.amount_in, pp.next_balances));
                    minus_success += 1;
                }
                (r, p) => panic!("exact-out maximum-minus-one must succeed {r:?} {p:?}"),
            }
            let rr_max = reference::exact_out(&b, &a, &s, &fee, &target_max, i, j, bpt);
            let pp_max = prod_result(prod::quote_exact_out(
                &b,
                &a,
                &s,
                &fee,
                &target_max,
                i,
                j,
                bpt,
            ));
            match (rr_max, pp_max) {
                (Ok(rr), Ok(pp)) => {
                    assert_eq!((rr.out, rr.next), (pp.amount_in, pp.next_balances));
                    maximum_success += 1;
                }
                (r, p) => panic!("exact-out maximum must succeed {r:?} {p:?}"),
            }
            let rr_plus = reference::exact_out(&b, &a, &s, &fee, &target_plus, i, j, bpt);
            let pp_plus = prod_result(prod::quote_exact_out(
                &b,
                &a,
                &s,
                &fee,
                &target_plus,
                i,
                j,
                bpt,
            ));
            match (rr_plus, pp_plus) {
                (Err(r), Err(p)) => {
                    assert_eq!(r, p);
                    *plus_errors.entry(r).or_default() += 1;
                }
                (r, p) => panic!("exact-out maximum-plus-one must fail {r:?} {p:?}"),
            }
        }
    }
    println!("exact-out boundary successful_minus={minus_success} successful_maximum={maximum_success} plus_one_errors={plus_errors:?}");
    assert_eq!((minus_success, maximum_success), (20, 20));
}

#[test]
fn bpt_swap_given_in_and_given_out_each_have_200_samples_per_direction() {
    let mut rng = Rng(0xb9a55a9_u64);
    let mut counts = [0usize; 4];
    let mut policy_counts = [0usize; 3];
    let mut rate_states = 0usize;
    let mut pending_nonzero = 0usize;
    let mut fee_class_cases = [[0usize; 5]; 4];
    let mut imbalance_counts = [0usize; 4];
    let mut large_amount_counts = [0usize; 4];
    let mut amount_ge_30_counts = [0usize; 4];
    let mut attempts = [0usize; 4];
    let mut error_counts = [
        BTreeMap::<String, usize>::new(),
        BTreeMap::new(),
        BTreeMap::new(),
        BTreeMap::new(),
    ];
    while counts.iter().any(|x| *x < 200) {
        let len = 3 + rng.range(4);
        let bpt = rng.range(len);
        let severe_token = if rng.range(3) == 0 {
            Some(
                (0..len)
                    .filter(|&i| i != bpt)
                    .nth(rng.range(len - 1))
                    .unwrap(),
            )
        } else {
            None
        };
        let mut balances = Vec::with_capacity(len);
        let mut scales = Vec::with_capacity(len);
        let mut rates_ref = Vec::with_capacity(len);
        let mut rates_prod = Vec::with_capacity(len);
        let mut policy = vec![false; len];
        for i in 0..len {
            if i == bpt {
                balances.push(if rng.range(5) == 0 {
                    BigUint::zero()
                } else {
                    valid_amount(&mut rng).max(BigUint::from(10u64).pow(24))
                });
                scales.push(BigUint::from(ONE));
                rates_ref.push(None);
                rates_prod.push(None);
            } else {
                let decimal_scale = BigUint::from(10u32).pow(36 - rng.range(19) as u32);
                let has_rate = severe_token.is_none() && rng.range(3) != 0;
                if has_rate {
                    let current = rng.coin_rate(i + counts[0]);
                    let old = rng.coin_rate(i + counts[1] + 2);
                    let scale = &decimal_scale * &current / BigUint::from(ONE);
                    let target = match severe_token {
                        Some(severe) if i == severe => BigUint::from(10u32).pow(20),
                        Some(_) => BigUint::from(10u32).pow(23),
                        None => {
                            BigUint::from(1u64 + rng.next() % 100) * BigUint::from(10u32).pow(20)
                        }
                    };
                    balances.push(
                        (((&target * BigUint::from(ONE)) + &scale - 1u8) / &scale)
                            .max(BigUint::one()),
                    );
                    scales.push(scale.max(BigUint::one()));
                    rates_ref.push(Some(reference::Rate {
                        current: current.clone(),
                        old: old.clone(),
                    }));
                    rates_prod.push(Some(prod::CachedRate { current, old }));
                    policy[i] = rng.range(2) == 0;
                    rate_states += 1;
                } else {
                    let scale = decimal_scale;
                    let target = match severe_token {
                        Some(severe) if i == severe => BigUint::from(10u32).pow(20),
                        Some(_) => BigUint::from(10u32).pow(23),
                        None => {
                            BigUint::from(1u64 + rng.next() % 100) * BigUint::from(10u32).pow(20)
                        }
                    };
                    balances.push(
                        (((&target * BigUint::from(ONE)) + &scale - 1u8) / &scale)
                            .max(BigUint::one()),
                    );
                    scales.push(scale);
                    rates_ref.push(None);
                    rates_prod.push(None);
                }
            }
        }
        let policy_kind = counts.iter().sum::<usize>() % 3;
        let pool_wide = policy_kind < 2;
        if pool_wide {
            policy[0] = policy_kind == 0;
        } else {
            for i in 0..len {
                if rates_ref[i].is_none() {
                    policy[i] = false;
                }
            }
        }
        policy_counts[policy_kind] += 1;
        let amp = if severe_token.is_some() {
            BigUint::from(100_000u32)
        } else {
            BigUint::from(1000u32 + rng.range(4_999_001) as u32)
        };
        let current_scaled = (0..len)
            .filter(|&i| i != bpt)
            .map(|i| scaled_balance(&balances[i], &scales[i]))
            .collect::<Vec<_>>();
        let relation = if severe_token.is_some() {
            0
        } else {
            counts.iter().sum::<usize>() % 3
        };
        let prior_scaled = current_scaled
            .iter()
            .map(|x| match relation {
                0 => x / 2u8,
                1 => x.clone(),
                _ => x * 2u8,
            })
            .map(|x| x.max(BigUint::one()))
            .collect::<Vec<_>>();
        let last_amp = if relation == 1 {
            amp.clone()
        } else {
            BigUint::from(1000u32 + rng.range(4_999_001) as u32)
        };
        let last_inv = match reference::invariant(&last_amp, &prior_scaled) {
            Ok(v) => v,
            Err(e) => panic!("swap last invariant error={e} prior={prior_scaled:?} balances={balances:?} scales={scales:?} amp={amp} last_amp={last_amp}"),
        };
        let protocol_fee = match counts.iter().sum::<usize>() % 3 {
            0 => BigUint::zero(),
            1 => BigUint::from(1_000_000_000_000u64 + rng.next() % 99_000_000_000_000_000),
            _ => BigUint::from(ONE),
        };
        let yield_fee = match counts.iter().sum::<usize>() % 3 {
            0 => BigUint::zero(),
            1 => BigUint::from(1_000_000_000_000u64 + rng.next() % 99_000_000_000_000_000),
            _ => BigUint::from(ONE),
        };
        let current_invariant = reference::invariant(&amp, &current_scaled).unwrap();
        let total = &current_invariant * BigUint::from(1u32 + rng.range(3) as u32) + &balances[bpt];
        let sv_ref = reference::supply_view(
            &balances,
            &scales,
            bpt,
            &rates_ref,
            &policy,
            pool_wide,
            &total,
            &last_amp,
            &last_inv,
            &protocol_fee,
            &yield_fee,
        );
        let sv_ref = sv_ref.unwrap();
        if !sv_ref.pending.is_zero() {
            pending_nonzero += 1;
        }
        let fee = match rng.range(5) {
            0 => BigUint::zero(),
            1 => BigUint::from(1u64),
            2 => BigUint::from(1_000_000_000_000u64 + rng.next() % 99_000_000_000_000_000),
            3 => BigUint::from(100_000_000_000_000_000u64 + rng.next() % 900_000_000_000_000_000),
            _ => BigUint::from(ONE),
        };
        let token = (0..len)
            .filter(|i| *i != bpt)
            .nth(rng.range(len - 1))
            .unwrap();
        for (slot, index_in, index_out, given_out) in [
            (0, token, bpt, false),
            (1, bpt, token, false),
            (2, token, bpt, true),
            (3, bpt, token, true),
        ] {
            let amount = if index_in == bpt || index_out == bpt {
                let reserve = if given_out && index_out == bpt || !given_out && index_in == bpt {
                    &sv_ref.actual
                } else {
                    &balances[if given_out { index_out } else { index_in }]
                };
                relative_amount(&mut rng, reserve)
            } else {
                relative_amount(
                    &mut rng,
                    &balances[if given_out { index_out } else { index_in }],
                )
            };
            if counts[slot] < 200 {
                attempts[slot] += 1;
                let min_scaled = current_scaled.iter().min().unwrap();
                let max_scaled = current_scaled.iter().max().unwrap();
                let reserve = if (index_in == bpt && !given_out) || (index_out == bpt && given_out)
                {
                    &sv_ref.actual
                } else {
                    &balances[if given_out { index_out } else { index_in }]
                };
                let fee_class = if fee.is_zero() {
                    0
                } else if fee == BigUint::one() {
                    1
                } else if &fee < &BigUint::from(100_000_000_000_000_000u64) {
                    2
                } else if &fee < &BigUint::from(ONE) {
                    3
                } else {
                    4
                };
                fee_class_cases[slot][fee_class] += 1;
                let result = assert_swap_matches_with_state(
                    &balances,
                    &scales,
                    bpt,
                    &total,
                    &last_amp,
                    &last_inv,
                    &protocol_fee,
                    &amp,
                    &fee,
                    &amount,
                    index_in,
                    index_out,
                    given_out,
                    &rates_ref,
                    &rates_prod,
                    &policy,
                    pool_wide,
                    &yield_fee,
                );
                match result {
                    Ok(_) => {
                        counts[slot] += 1;
                        if max_scaled >= &(min_scaled * 1_000u32) {
                            imbalance_counts[slot] += 1;
                        }
                        if amount.clone() * 100u32 >= *reserve {
                            large_amount_counts[slot] += 1;
                        }
                        if amount.clone() * 100u32 >= reserve.clone() * 30u32 {
                            amount_ge_30_counts[slot] += 1;
                        }
                    }
                    Err(code) => {
                        *error_counts[slot].entry(code).or_default() += 1;
                    }
                }
            }
        }
    }
    println!("BPT swap valid_counts={counts:?} attempts={attempts:?} success_rates={:?} fee_class_cases_by_direction={fee_class_cases:?} imbalance_ge_1000_by_direction={imbalance_counts:?} amount_ge_1pct_by_direction={large_amount_counts:?} amount_ge_30pct_by_direction={amount_ge_30_counts:?} errors_by_direction={error_counts:?} policy_counts={policy_counts:?} rate_states={rate_states} pending_nonzero={pending_nonzero}", counts.iter().zip(&attempts).map(|(ok, all)| (*ok as f64) / (*all as f64)).collect::<Vec<_>>());
    assert_eq!(counts, [200, 200, 200, 200]);
    assert!(
        policy_counts.iter().all(|x| *x >= 50),
        "BPT swap policies {policy_counts:?}"
    );
    assert!(rate_states >= 150, "BPT swap rate states {rate_states}");
    assert!(
        fee_class_cases.iter().flatten().all(|x| *x >= 20),
        "BPT swap fee class cases {fee_class_cases:?}"
    );
    assert!(
        imbalance_counts.iter().all(|x| *x >= 50),
        "BPT swap imbalance counts {imbalance_counts:?}"
    );
    assert!(
        large_amount_counts.iter().all(|x| *x >= 50),
        "BPT swap large amount counts {large_amount_counts:?}"
    );
    assert!(
        amount_ge_30_counts.iter().all(|x| *x >= 10),
        "BPT swap amount >=30% counts {amount_ge_30_counts:?}"
    );
    assert!(
        counts
            .iter()
            .zip(&attempts)
            .all(|(ok, all)| ok * 100 >= all * 30),
        "BPT swap success rates counts={counts:?} attempts={attempts:?}"
    );
}

fn assert_exact_in_error(
    balances: &[BigUint],
    scales: &[BigUint],
    amp: &BigUint,
    fee: &BigUint,
    input: &BigUint,
    index_in: usize,
    index_out: usize,
    bpt: usize,
    code: &str,
) {
    let rr = reference::exact_in(balances, amp, scales, fee, input, index_in, index_out, bpt);
    let pp = prod::quote_exact_in(balances, amp, scales, fee, input, index_in, index_out, bpt);
    assert_eq!(rr, Err(code.to_owned()));
    assert_eq!(pp.unwrap_err().0, code);
}

#[test]
fn rejection_categories_have_ten_distinct_states_and_exact_codes() {
    let mut rng = Rng(0xfeed_cafe);
    let amp = BigUint::from(100_000u32);
    let fee = BigUint::zero();
    let mut category_counts = [0usize; 12];
    for _ in 0..10 {
        let mut b = vec![
            valid_amount(&mut rng),
            BigUint::from(ONE),
            valid_amount(&mut rng),
        ];
        let s = vec![BigUint::from(ONE); 3];
        assert_exact_in_error(&b, &s, &amp, &fee, &BigUint::zero(), 0, 2, 1, "ZERO_INPUT");
        b[0] += BigUint::one();
        assert_exact_in_error(
            &b,
            &s,
            &amp,
            &fee,
            &BigUint::from(1u32),
            0,
            0,
            1,
            "BALANCER_COMPOSABLE_INDEX",
        );
        category_counts[0] += 1;
        category_counts[1] += 1;
    }
    for _ in 0..10 {
        let b = vec![
            valid_amount(&mut rng),
            BigUint::from(ONE),
            valid_amount(&mut rng),
        ];
        let s = vec![BigUint::from(ONE); 3];
        let rr = reference::exact_out(&b, &amp, &s, &fee, &BigUint::zero(), 0, 2, 1);
        let pp = prod::quote_exact_out(&b, &amp, &s, &fee, &BigUint::zero(), 0, 2, 1);
        assert_eq!(rr, Err("EXACT_OUT_ZERO_OUTPUT".into()));
        assert_eq!(pp.unwrap_err().0, "EXACT_OUT_ZERO_OUTPUT");
        category_counts[2] += 1;
    }
    for k in 0..10 {
        let b = vec![
            valid_amount(&mut rng),
            BigUint::from(ONE),
            valid_amount(&mut rng),
        ];
        let mut s = vec![BigUint::from(ONE); 3];
        s.pop();
        let rr = reference::exact_in(&b, &amp, &s, &fee, &BigUint::one(), 0, 2, 1);
        let pp = prod::quote_exact_in(&b, &amp, &s, &fee, &BigUint::one(), 0, 2, 1);
        assert_eq!(rr, Err("BALANCER_COMPOSABLE_LENGTH".into()));
        assert_eq!(
            pp.unwrap_err().0,
            "BALANCER_COMPOSABLE_LENGTH",
            "length state {k}"
        );
        category_counts[3] += 1;
    }
    for k in 0..10 {
        let b = vec![
            valid_amount(&mut rng),
            BigUint::from(ONE),
            valid_amount(&mut rng),
        ];
        let s = vec![BigUint::from(ONE); 3];
        assert_exact_in_error(
            &b,
            &s,
            &amp,
            &fee,
            &BigUint::one(),
            10 + k,
            2,
            1,
            "BALANCER_COMPOSABLE_INDEX",
        );
        category_counts[4] += 1;
    }
    for _ in 0..10 {
        let b = vec![
            valid_amount(&mut rng),
            BigUint::from(ONE),
            valid_amount(&mut rng),
        ];
        let mut s = vec![BigUint::from(ONE); 3];
        s[1] = BigUint::from(ONE) + BigUint::one();
        assert_exact_in_error(
            &b,
            &s,
            &amp,
            &fee,
            &BigUint::one(),
            0,
            2,
            1,
            "BALANCER_COMPOSABLE_BPT_STATE",
        );
        category_counts[5] += 1;
    }
    for k in 0..10 {
        let b = vec![
            valid_amount(&mut rng),
            BigUint::from(ONE),
            valid_amount(&mut rng),
        ];
        let s = vec![BigUint::from(ONE); 3];
        assert_exact_in_error(
            &b,
            &s,
            &BigUint::from(999u32 - k as u32),
            &fee,
            &BigUint::one(),
            0,
            2,
            1,
            "BALANCER_COMPOSABLE_AMP",
        );
        category_counts[6] += 1;
    }
    for k in 0..10 {
        let b = vec![
            valid_amount(&mut rng),
            BigUint::from(ONE),
            valid_amount(&mut rng),
        ];
        let s = vec![BigUint::from(ONE); 3];
        assert_exact_in_error(
            &b,
            &s,
            &amp,
            &(BigUint::from(ONE) + 1u32 + k as u32),
            &BigUint::one(),
            0,
            2,
            1,
            "BALANCER_COMPOSABLE_FEE",
        );
        category_counts[7] += 1;
    }
    for _ in 0..10 {
        let b = vec![
            valid_amount(&mut rng),
            BigUint::from(ONE),
            valid_amount(&mut rng),
        ];
        let mut s = vec![BigUint::from(ONE); 3];
        s[2] = BigUint::zero();
        assert_exact_in_error(
            &b,
            &s,
            &amp,
            &fee,
            &BigUint::one(),
            0,
            2,
            1,
            "BALANCER_COMPOSABLE_SCALE",
        );
        category_counts[8] += 1;
    }
    for k in 0..10 {
        let mut b = vec![
            valid_amount(&mut rng),
            BigUint::from(ONE),
            valid_amount(&mut rng),
        ];
        b[0] = (BigUint::from(1u32) << 112) + k as u32;
        let s = vec![BigUint::from(ONE); 3];
        assert_exact_in_error(
            &b,
            &s,
            &amp,
            &fee,
            &BigUint::one(),
            0,
            2,
            1,
            "BALANCER_COMPOSABLE_UINT112",
        );
        category_counts[9] += 1;
    }
    for k in 0..10 {
        let b = vec![
            valid_amount(&mut rng),
            BigUint::from(ONE),
            valid_amount(&mut rng),
        ];
        let s = vec![BigUint::from(ONE); 3];
        let target = &b[2] + k as u32;
        let rr = reference::exact_out(&b, &amp, &s, &fee, &target, 0, 2, 1);
        let pp = prod::quote_exact_out(&b, &amp, &s, &fee, &target, 0, 2, 1);
        assert_eq!(rr, Err("INSUFFICIENT_LIQUIDITY".into()));
        assert_eq!(pp.unwrap_err().0, "INSUFFICIENT_LIQUIDITY");
        category_counts[10] += 1;
    }
    for k in 0..10 {
        let b = vec![valid_amount(&mut rng), valid_amount(&mut rng)];
        let s = vec![BigUint::from(ONE); 2];
        let input = BigUint::from(1u32 + k);
        let rr = reference::bpt_exact_in(&b, &amp, &s, &fee, &input, &BigUint::zero(), 0, true);
        let pp = prod::quote_bpt_exact_in_after_fees(
            &b,
            &amp,
            &s,
            &fee,
            &input,
            &BigUint::zero(),
            0,
            true,
        );
        assert_eq!(rr, Err("BALANCER_COMPOSABLE_SUPPLY".into()));
        assert_eq!(pp.unwrap_err().0, "BALANCER_COMPOSABLE_SUPPLY");
        category_counts[11] += 1;
    }
    println!("rejection category counts zero_input,index,zero_output,length,index,bpt,amp,fee,scale,uint112,liquidity,supply={category_counts:?}");
    assert!(
        category_counts.iter().all(|x| *x >= 10),
        "rejection counts {category_counts:?}"
    );
    // No stable, finite input in this pinned integer domain reached the
    // 255-step non-convergence guard during the fixture corpus or the 200+ per
    // direction random campaigns, so no unreachable error was fabricated.
}

#[test]
fn random_rejection_categories_vary_coin_count_and_bpt_position() {
    let mut r = Rng(0xdecafbad);
    let mut categories = [0usize; 6];
    for _ in 0..10 {
        let (b, s, amp, fee, bpt) = random_state(&mut r);
        let under = (0..b.len()).filter(|&i| i != bpt).collect::<Vec<_>>();
        let i = under[0];
        let j = under[1];
        assert_exact_in_error(
            &b,
            &s,
            &amp,
            &fee,
            &BigUint::zero(),
            i,
            j,
            bpt,
            "ZERO_INPUT",
        );
        categories[0] += 1;
        assert_exact_in_error(
            &b,
            &s,
            &amp,
            &fee,
            &BigUint::one(),
            b.len() + 1,
            j,
            bpt,
            "BALANCER_COMPOSABLE_INDEX",
        );
        categories[1] += 1;
        let bpt_bad = b.clone();
        let mut scales_bad = s.clone();
        scales_bad[bpt] += BigUint::one();
        assert_exact_in_error(
            &bpt_bad,
            &scales_bad,
            &amp,
            &fee,
            &BigUint::one(),
            i,
            j,
            bpt,
            "BALANCER_COMPOSABLE_BPT_STATE",
        );
        categories[2] += 1;
        scales_bad = s.clone();
        scales_bad[j] = BigUint::zero();
        assert_exact_in_error(
            &bpt_bad,
            &scales_bad,
            &amp,
            &fee,
            &BigUint::one(),
            i,
            j,
            bpt,
            "BALANCER_COMPOSABLE_SCALE",
        );
        categories[3] += 1;
        assert_exact_in_error(
            &b,
            &s,
            &BigUint::from(999u32),
            &fee,
            &BigUint::one(),
            i,
            j,
            bpt,
            "BALANCER_COMPOSABLE_AMP",
        );
        categories[4] += 1;
        assert_exact_in_error(
            &b,
            &s,
            &amp,
            &(BigUint::from(ONE) + BigUint::one()),
            &BigUint::one(),
            i,
            j,
            bpt,
            "BALANCER_COMPOSABLE_FEE",
        );
        categories[5] += 1;
    }
    println!("random rejection categories={categories:?}");
    assert_eq!(categories, [10; 6]);
}

fn run_random_continuous_mixed_sequences() {
    let mut r = Rng(0x5e9_u64);
    let mut action_counts = [0usize; 6];
    let mut variation_groups = 0usize;
    for _ in 0..100 {
        let len = 3 + r.range(4);
        let bpt = r.range(len);
        let mut scales = Vec::with_capacity(len);
        let mut rates_ref = Vec::with_capacity(len);
        let mut rates_prod = Vec::with_capacity(len);
        let mut policy = vec![false; len];
        let mut balances = Vec::with_capacity(len);
        for i in 0..len {
            if i == bpt {
                balances.push(
                    BigUint::from(1_000_000u64 + r.next() % 1_000_000)
                        * BigUint::from(10u64).pow(18),
                );
                scales.push(BigUint::from(ONE));
                rates_ref.push(None);
                rates_prod.push(None);
            } else {
                let decimal_scale = BigUint::from(10u32).pow(36 - (6 + r.range(13)) as u32);
                let has_rate = r.range(3) != 0;
                let current = if has_rate {
                    r.coin_rate(i)
                } else {
                    BigUint::from(ONE)
                };
                let old = if has_rate {
                    r.coin_rate(i + 7)
                } else {
                    BigUint::from(ONE)
                };
                let scale = &decimal_scale * &current / BigUint::from(ONE);
                let target = BigUint::from(1u64 + r.next() % 100) * BigUint::from(10u32).pow(20);
                balances.push(
                    (((&target * BigUint::from(ONE)) + &scale - 1u8) / &scale).max(BigUint::one()),
                );
                scales.push(scale.max(BigUint::one()));
                if has_rate {
                    rates_ref.push(Some(reference::Rate {
                        current: current.clone(),
                        old: old.clone(),
                    }));
                    rates_prod.push(Some(prod::CachedRate { current, old }));
                    policy[i] = r.range(2) == 0;
                } else {
                    rates_ref.push(None);
                    rates_prod.push(None);
                }
            }
        }
        let mut amp = BigUint::from(100_000u32 + r.range(1_001) as u32);
        let fee = if r.range(4) == 0 {
            BigUint::zero()
        } else {
            BigUint::from(1_000_000_000_000u64 + r.next() % 99_000_000_000_000_000)
        };
        let scaled = (0..len)
            .filter(|&i| i != bpt)
            .map(|i| scaled_balance(&balances[i], &scales[i]))
            .collect::<Vec<_>>();
        let current_inv = reference::invariant(&amp, &scaled).unwrap();
        let mut total = &current_inv * BigUint::from(1u32 + r.range(3) as u32) + &balances[bpt];
        let mut last_amp = amp.clone();
        let mut last_inv = current_inv;
        let protocol_fee = if r.range(3) == 0 {
            BigUint::zero()
        } else if r.range(2) == 0 {
            BigUint::from(ONE)
        } else {
            BigUint::from(1_000_000_000_000u64 + r.next() % 99_000_000_000_000_000)
        };
        let protocol_yield_fee = if r.range(3) == 0 {
            BigUint::zero()
        } else if r.range(2) == 0 {
            BigUint::from(ONE)
        } else {
            BigUint::from(1_000_000_000_000u64 + r.next() % 99_000_000_000_000_000)
        };
        let pool_wide = r.range(3) != 2;
        if pool_wide {
            policy[0] = r.range(2) == 0;
        }
        let mut group_variation = false;
        let steps = 4 + r.range(3);
        for _step in 0..steps {
            if r.range(3) == 0 {
                amp = BigUint::from(100_000u32 + r.range(1_001) as u32);
                group_variation = true;
            }
            let action = r.range(6);
            action_counts[action] += 1;
            let under = (0..balances.len())
                .filter(|&i| i != bpt)
                .collect::<Vec<_>>();
            let in_pos = r.range(under.len());
            let out_pos = (in_pos + 1 + r.range(under.len() - 1)) % under.len();
            let token_in = under[in_pos];
            let token_out = under[out_pos];
            match action {
                0 => {
                    let amount = (&balances[token_in] / (100_000u32 + r.range(900_000) as u32))
                        .max(BigUint::one());
                    let rr = reference::exact_in(
                        &balances, &amp, &scales, &fee, &amount, token_in, token_out, bpt,
                    )
                    .unwrap();
                    let pp = prod::quote_exact_in(
                        &balances, &amp, &scales, &fee, &amount, token_in, token_out, bpt,
                    )
                    .unwrap();
                    assert_eq!(rr.out, pp.amount_out);
                    assert_eq!(rr.next, pp.next_balances);
                    balances = pp.next_balances;
                }
                1 => {
                    let amount = (&balances[token_out] / (100_000u32 + r.range(900_000) as u32))
                        .max(BigUint::one());
                    let rr = reference::exact_out(
                        &balances, &amp, &scales, &fee, &amount, token_in, token_out, bpt,
                    )
                    .unwrap();
                    let pp = prod::quote_exact_out(
                        &balances, &amp, &scales, &fee, &amount, token_in, token_out, bpt,
                    )
                    .unwrap();
                    assert_eq!(rr.out, pp.amount_in);
                    assert_eq!(rr.next, pp.next_balances);
                    balances = pp.next_balances;
                }
                2 | 3 | 4 | 5 => {
                    let (index_in, index_out, given_out, amount) = match action {
                        2 => (
                            token_in,
                            bpt,
                            false,
                            (balances[token_in].clone() / 100u8).max(BigUint::one()),
                        ),
                        3 => (
                            bpt,
                            token_out,
                            false,
                            (total.clone() / 1000u16).max(BigUint::one()),
                        ),
                        4 => (
                            token_in,
                            bpt,
                            true,
                            (total.clone() / 1000u16).max(BigUint::one()),
                        ),
                        _ => (
                            bpt,
                            token_out,
                            true,
                            relative_amount(&mut r, &balances[token_out]),
                        ),
                    };
                    let q = assert_swap_matches_with_state(
                        &balances,
                        &scales,
                        bpt,
                        &total,
                        &last_amp,
                        &last_inv,
                        &protocol_fee,
                        &amp,
                        &fee,
                        &amount,
                        index_in,
                        index_out,
                        given_out,
                        &rates_ref,
                        &rates_prod,
                        &policy,
                        pool_wide,
                        &protocol_yield_fee,
                    )
                    .unwrap();
                    balances = q.next_balances;
                    total = q.next_total_supply;
                    last_amp = q.last_join_exit_amp;
                    last_inv = q.last_join_exit_invariant;
                    rates_prod = q.next_rates.clone();
                    rates_ref = rates_prod
                        .iter()
                        .map(|rate| {
                            rate.as_ref().map(|rate| reference::Rate {
                                current: rate.current.clone(),
                                old: rate.old.clone(),
                            })
                        })
                        .collect();
                    if rates_ref.iter().any(|rate| rate.is_some()) {
                        group_variation = true;
                    }
                }
                _ => unreachable!(),
            }
        }
        if group_variation {
            variation_groups += 1;
        }
    }
    assert!(
        action_counts.iter().all(|x| *x >= 50),
        "sequence actions {action_counts:?}"
    );
    println!("random sequence action counts={action_counts:?} variation_groups={variation_groups}");
    assert!(
        variation_groups >= 50,
        "sequence variation groups {variation_groups}"
    );
}

#[test]
fn random_continuous_mixed_sequences_have_four_to_six_random_steps() {
    run_random_continuous_mixed_sequences();
}

#[test]
fn fee_zero_and_fee_one_are_compared_on_both_exact_out_paths() {
    let balances = vec![
        BigUint::from(10u64).pow(24),
        BigUint::from(ONE),
        BigUint::from(2u64) * BigUint::from(10u64).pow(24),
    ];
    let scales = vec![BigUint::from(ONE); 3];
    let amp = BigUint::from(100_000u32);
    let input = BigUint::from(10u64).pow(18);
    let output = BigUint::from(10u64).pow(18);
    for fee in [BigUint::zero(), BigUint::from(ONE)] {
        let rr = reference::exact_in(&balances, &amp, &scales, &fee, &input, 0, 2, 1);
        let pp = prod_result(prod::quote_exact_in(
            &balances, &amp, &scales, &fee, &input, 0, 2, 1,
        ));
        assert_eq!(
            rr,
            pp.map(|x| reference::Q {
                out: x.amount_out,
                next: x.next_balances
            })
        );
        let rr = reference::exact_out(&balances, &amp, &scales, &fee, &output, 0, 2, 1);
        let pp = prod_result(prod::quote_exact_out(
            &balances, &amp, &scales, &fee, &output, 0, 2, 1,
        ));
        assert_eq!(
            rr.map(|x| (x.out, x.next)),
            pp.map(|x| (x.amount_in, x.next_balances))
        );
    }
}

fn composable_log_target(r: &mut Rng, max: &BigUint) -> BigUint {
    let bits = max.bits() as usize;
    let exponent = r.range(bits.max(1));
    let low = BigUint::one() << exponent;
    let high = max.min(&((BigUint::one() << (exponent + 1)) - 1u8)).clone();
    if high < low {
        max.clone()
    } else {
        let width = &high - &low + 1u8;
        low + BigUint::from(r.next()) % width
    }
}

fn composable_max_target(
    balances: &[BigUint],
    amp: &BigUint,
    scales: &[BigUint],
    fee: &BigUint,
    i: usize,
    j: usize,
    bpt: usize,
) -> BigUint {
    let mut lo = BigUint::one();
    let mut hi = &balances[j] - 1u8;
    let mut best = BigUint::zero();
    while lo <= hi {
        let mid = (&lo + &hi) / 2u8;
        if reference::exact_out(balances, amp, scales, fee, &mid, i, j, bpt).is_ok() {
            best = mid;
            lo = best.clone() + 1u8;
        } else if mid.is_zero() {
            break;
        } else {
            hi = mid - 1u8;
        }
    }
    best
}

#[test]
fn composable_arbitrary_exact_out_targets_cover_every_ordered_pair() {
    let mut r = Rng(0x0c0d_2026_1229);
    let mut successful = 0usize;
    let mut rejected = 0usize;
    let mut error_counts = BTreeMap::<String, usize>::new();
    let mut ordered_pairs = BTreeMap::<(usize, usize, usize), usize>::new();
    let mut state_index = 0usize;
    let mut valid_states = 0usize;
    while valid_states < 40 {
        state_index += 1;
        let (balances, scales, amp, fee, bpt) = random_state(&mut r);
        // Keep the supplement focused on a fixed three-token composable pool
        // with BPT at index 2. This gives both ordered underlying directions
        // forty independent states while avoiding repeated capacity searches
        // across changing pair shapes.
        if balances.len() != 3
            || bpt != 2
            || fee >= BigUint::from(ONE)
            || balances.iter().any(|balance| balance.bits() > 112)
        {
            continue;
        }
        let under = (0..balances.len())
            .filter(|&k| k != bpt)
            .collect::<Vec<_>>();
        let pair_maxima = under
            .iter()
            .flat_map(|&i| under.iter().filter(move |&&j| j != i).map(move |&j| (i, j)))
            .map(|(i, j)| {
                (
                    i,
                    j,
                    composable_max_target(&balances, &amp, &scales, &fee, i, j, bpt),
                )
            })
            .collect::<Vec<_>>();
        if pair_maxima
            .iter()
            .any(|(_, _, max)| *max <= BigUint::from(8u8))
        {
            continue;
        }
        let mut state_success = 0usize;
        for &i in &under {
            for &j in &under {
                if i == j {
                    continue;
                }
                let max = pair_maxima
                    .iter()
                    .find(|(pair_i, pair_j, _)| *pair_i == i && *pair_j == j)
                    .unwrap()
                    .2
                    .clone();
                assert!(
                    max > BigUint::from(8u8),
                    "capacity too small at state={state_index} pair={i}->{j} fee={fee} balances={balances:?} scales={scales:?} amp={amp} bpt={bpt}"
                );
                let targets = [
                    composable_log_target(&mut r, &max),
                    (&max / 8u8).max(BigUint::one()),
                    (&max / 4u8).max(BigUint::one()),
                    max.clone(),
                    &max + 1u8,
                ];
                for target in targets {
                    let rr =
                        reference::exact_out(&balances, &amp, &scales, &fee, &target, i, j, bpt);
                    let pp = prod_result(prod::quote_exact_out(
                        &balances, &amp, &scales, &fee, &target, i, j, bpt,
                    ));
                    match (rr, pp) {
                        (Ok(rr), Ok(pp)) => {
                            assert_eq!(rr.out, pp.amount_in);
                            assert_eq!(rr.next, pp.next_balances);
                            assert_eq!(pp.next_balances[j], &balances[j] - &target);
                            let rin = reference::exact_in(
                                &balances, &amp, &scales, &fee, &rr.out, i, j, bpt,
                            );
                            let pin = prod_result(prod::quote_exact_in(
                                &balances, &amp, &scales, &fee, &rr.out, i, j, bpt,
                            ));
                            match (rin, pin) {
                                (Ok(rin), Ok(pin)) => {
                                    assert_eq!(rin.out, pin.amount_out);
                                    assert_eq!(rin.next, pin.next_balances);
                                }
                                (Err(code), Err(actual)) => assert_eq!(code, actual),
                                (Err(code), Ok(_)) => panic!("ExactIn reference rejected {code}"),
                                (Ok(_), Err(error)) => {
                                    panic!("ExactIn production rejected {error}")
                                }
                            }
                            successful += 1;
                            state_success += 1;
                            *ordered_pairs
                                .entry((balances.len(), bpt, i * 10 + j))
                                .or_default() += 1;
                        }
                        (Err(code), Err(actual)) => {
                            assert_eq!(code, actual);
                            *error_counts.entry(code).or_default() += 1;
                            rejected += 1;
                        }
                        (Err(code), Ok(_)) => {
                            panic!("reference rejected {code}, production accepted")
                        }
                        (Ok(_), Err(error)) => {
                            panic!("reference accepted, production rejected {error}")
                        }
                    }
                }
            }
        }
        assert!(state_success >= (under.len() * (under.len() - 1) * 3));
        valid_states += 1;
    }
    eprintln!(
        "composable arbitrary exact-out successful={successful} rejected={rejected} pairs={} errors={error_counts:?}",
        ordered_pairs.len()
    );
    assert!(successful >= 150);
    assert!(
        ordered_pairs.len() >= 2,
        "ordered pair coverage={ordered_pairs:?}"
    );
    assert!(
        ordered_pairs.values().all(|count| *count >= 150),
        "each ordered asset pair needs at least 150 successful targets: {ordered_pairs:?}"
    );
}
