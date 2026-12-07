//! Binds standard ERC20 routes to MixedV2V3Swap and the quoted physical pools.
use crate::{
    address,
    bound_v2::{code_hash, nonzero_address},
    bound_v2_exact_out::validate_evm_scope,
    exact_out::{self, ExactOutPlan},
    v3_swap, verify_plan_hash, Context, Plan, Transaction,
};
use serde::{Deserialize, Serialize};
use std::collections::{btree_map::Entry, BTreeMap, BTreeSet};
use tiny_keccak::{Hasher, Keccak};
use xone_domain::{err, hash, v2_swap, Amount, Pool, Result, SnapshotRef};
use xone_routing::Edge;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Factory {
    pub address: String,
    pub code_sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Executor {
    pub target: String,
    pub code_sha256: String,
    pub v2_factory: Factory,
    pub v3_factory: Factory,
    pub token_code_sha256: BTreeMap<String, String>,
}

impl Executor {
    pub fn validate(&self) -> Result<()> {
        nonzero_address(&self.target)?;
        code_hash(&self.code_sha256)?;
        for factory in [&self.v2_factory, &self.v3_factory] {
            nonzero_address(&factory.address)?;
            code_hash(&factory.code_sha256)?;
        }
        if self.v2_factory.code_sha256 != v2_swap::FACTORY_CODE_SHA256
            || self.v2_factory.address == self.v3_factory.address
            || self.target == self.v2_factory.address
            || self.target == self.v3_factory.address
            || !(2..=128).contains(&self.token_code_sha256.len())
        {
            return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
        }
        for (token, digest) in &self.token_code_sha256 {
            nonzero_address(token)?;
            code_hash(digest)?;
        }
        Ok(())
    }

    pub fn supports_pool(&self, pool: &Pool) -> bool {
        pool.token_behavior == "standard"
            && pool.pool_id != self.target
            && pool.pool_id != self.v2_factory.address
            && pool.pool_id != self.v3_factory.address
            && !self.token_code_sha256.contains_key(&pool.pool_id)
            && self.token_code_sha256.contains_key(&pool.token0)
            && self.token_code_sha256.contains_key(&pool.token1)
            && match pool.protocol.as_str() {
                v2_swap::PROFILE => {
                    pool.adapter_version == v2_swap::ADAPTER
                        && pool.fee_numerator == 3
                        && pool.fee_denominator == 1_000
                        && pool.v2.as_ref().is_some_and(|state| {
                            state.factory == self.v2_factory.address
                                && state.code_sha256 == v2_swap::PAIR_CODE_SHA256
                                && state.swap.as_ref().is_some_and(|swap| {
                                    swap.factory_code_sha256 == self.v2_factory.code_sha256
                                        && swap.raw_balance0 == pool.reserve0
                                        && swap.raw_balance1 == pool.reserve1
                                        && swap.unlocked
                                })
                        })
                }
                v3_swap::PROFILE => {
                    pool.fee_denominator == 1_000_000
                        && pool.fee_numerator < pool.fee_denominator
                        && pool.v3.as_ref().is_some_and(|state| {
                            state.factory == self.v3_factory.address
                                && state.factory_code_sha256 == self.v3_factory.code_sha256
                                && state.implementation.is_empty()
                                && state.implementation_code_sha256.is_empty()
                        })
                }
                _ => false,
            }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Hop {
    pub pool: String,
    pub token_in: String,
    pub token_out: String,
    pub fee: u32,
    pub v3: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Leg {
    pub hops: Vec<Hop>,
    pub quoted_input: Amount,
    pub quoted_output: Amount,
}

#[derive(Clone, Debug, Serialize)]
pub struct BoundSwap {
    pub transaction: Transaction,
    pub executor: Executor,
    pub legs: Vec<Leg>,
    pub code_dependencies: BTreeMap<String, String>,
    pub pool_state_hashes: BTreeMap<String, String>,
    pub max_input: Amount,
    pub min_output: Amount,
    pub exact_out: bool,
    pub binding_hash: String,
}

struct Route<'a> {
    edges: &'a [Edge],
    input: &'a Amount,
    output: &'a Amount,
}

pub fn bind_exact_in(plan: &Plan, pools: &[Pool], executor: &Executor) -> Result<BoundSwap> {
    verify_plan_hash(plan)?;
    if plan.allocation.refund != Amount::zero() {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    }
    bind(
        &plan.context,
        &plan.snapshot,
        &plan.plan_hash,
        pools,
        executor,
        plan.allocation.routes.iter().map(|route| Route {
            edges: &route.path.edges,
            input: &route.amount_in,
            output: &route.amount_out,
        }),
        &plan.allocation.sell_amount,
        &plan.min_buy_amount,
        false,
    )
}

pub fn bind_exact_out(
    plan: &ExactOutPlan,
    pools: &[Pool],
    executor: &Executor,
) -> Result<BoundSwap> {
    exact_out::verify(plan)?;
    if plan.allocation.gross_output() != &plan.allocation.target_output
        || plan.allocation.routes.iter().any(|route| {
            route.output_target() != &route.amount_out
                || !route.intermediate_surplus.is_empty()
                || !route.intermediate_transfer_fees.is_empty()
        })
    {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    }
    bind(
        &plan.context,
        &plan.snapshot,
        &plan.plan_hash,
        pools,
        executor,
        plan.allocation.routes.iter().map(|route| Route {
            edges: &route.edges,
            input: &route.amount_in,
            output: &route.amount_out,
        }),
        &plan.max_sell_amount,
        &plan.allocation.target_output,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn bind<'a>(
    context: &Context,
    snapshot: &SnapshotRef,
    plan_hash: &str,
    pools: &[Pool],
    executor: &Executor,
    routes: impl ExactSizeIterator<Item = Route<'a>>,
    max_input: &Amount,
    min_output: &Amount,
    exact_out: bool,
) -> Result<BoundSwap> {
    if !(1..=8).contains(&routes.len())
        || !context.chain_key.starts_with("evm:")
        || context.recipient == executor.target
        || context.caller == executor.target
    {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    }
    executor.validate()?;
    validate_evm_scope(snapshot, pools, context)?;
    for value in [
        &context.caller,
        &context.recipient,
        &context.sell_token,
        &context.buy_token,
    ] {
        nonzero_address(value).map_err(|_| err("EXECUTION_ADAPTER_UNSUPPORTED"))?;
    }
    let mut legs = Vec::with_capacity(routes.len());
    let mut code_dependencies = BTreeMap::from([
        (executor.target.clone(), executor.code_sha256.clone()),
        (
            executor.v2_factory.address.clone(),
            executor.v2_factory.code_sha256.clone(),
        ),
        (
            executor.v3_factory.address.clone(),
            executor.v3_factory.code_sha256.clone(),
        ),
    ]);
    let mut pool_state_hashes = BTreeMap::new();
    for route in routes {
        if !(1..=8).contains(&route.edges.len())
            || route.input.0.bits() > 255
            || route.output.0.bits() > 255
        {
            return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
        }
        let mut current = context.sell_token.as_str();
        let mut seen = BTreeSet::new();
        let mut hops = Vec::with_capacity(route.edges.len());
        for edge in route.edges {
            let pool = pools
                .iter()
                .find(|pool| pool.pool_id == edge.pool_id)
                .filter(|pool| executor.supports_pool(pool))
                .ok_or_else(|| err("EXECUTION_ADAPTER_UNSUPPORTED"))?;
            let (input, output) = if edge.zero_for_one {
                (&pool.token0, &pool.token1)
            } else {
                (&pool.token1, &pool.token0)
            };
            if current != input
                || edge.to != *output
                || edge.protocol != pool.protocol
                || edge.orca_two_hop
                || edge.from_token.as_ref().is_some_and(|from| from != input)
                || pool.chain_key != context.chain_key
                || pool.token0 >= pool.token1
                || pool.pool_id == context.caller
                || pool.pool_id == context.recipient
                || [input, output].into_iter().any(|token| {
                    code_dependencies
                        .get(token)
                        .is_some_and(|digest| digest != &executor.token_code_sha256[token])
                })
                || !seen.insert(&pool.pool_id)
            {
                return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
            }
            let v3 = pool.protocol == v3_swap::PROFILE;
            if let Entry::Vacant(entry) = pool_state_hashes.entry(pool.pool_id.clone()) {
                let digest = pool
                    .v3
                    .as_ref()
                    .map(|state| &state.code_sha256)
                    .or_else(|| pool.v2.as_ref().map(|state| &state.code_sha256))
                    .ok_or_else(|| err("EXECUTION_ADAPTER_UNSUPPORTED"))?;
                code_hash(digest)?;
                code_dependencies.insert(pool.pool_id.clone(), digest.clone());
                entry.insert(hash(pool)?);
            }
            for token in [input, output] {
                code_dependencies.insert(token.clone(), executor.token_code_sha256[token].clone());
            }
            hops.push(Hop {
                pool: pool.pool_id.clone(),
                token_in: input.clone(),
                token_out: output.clone(),
                fee: if v3 { pool.fee_numerator as u32 } else { 0 },
                v3,
            });
            current = output;
        }
        if current != context.buy_token {
            return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
        }
        legs.push(Leg {
            hops,
            quoted_input: route.input.clone(),
            quoted_output: route.output.clone(),
        });
    }
    let limit = if exact_out { max_input } else { min_output };
    let mut bound = BoundSwap {
        transaction: Transaction {
            chain_key: context.chain_key.clone(),
            from: context.caller.clone(),
            to: executor.target.clone(),
            data: format!(
                "0x{}",
                hex::encode(encode(context, exact_out, limit, &legs)?)
            ),
            value: Amount::zero(),
        },
        executor: executor.clone(),
        legs,
        code_dependencies,
        pool_state_hashes,
        max_input: max_input.clone(),
        min_output: min_output.clone(),
        exact_out,
        binding_hash: String::new(),
    };
    bound.binding_hash = hash(&("mixed-v2-v3-swap/1", snapshot, plan_hash, &bound))?;
    Ok(bound)
}

fn encode(context: &Context, exact_out: bool, limit: &Amount, legs: &[Leg]) -> Result<Vec<u8>> {
    let mut keccak = Keccak::v256();
    keccak.update(b"execute(bool,address,address,address,uint256,uint256,(uint256,(address,address,address,uint24,bool)[])[])");
    let mut digest = [0; 32];
    keccak.finalize(&mut digest);
    let mut data = digest[..4].to_vec();
    data.extend(word(u64::from(exact_out)));
    for owner in [&context.recipient, &context.sell_token, &context.buy_token] {
        data.extend(address_word(owner)?);
    }
    data.extend(limit.to_be_bytes()?);
    data.extend(word(context.deadline_ms / 1_000));
    data.extend(word(7 * 32));
    data.extend(word(legs.len() as u64));
    let mut offset = legs.len() * 32;
    for leg in legs {
        data.extend(word(offset as u64));
        offset += (3 + leg.hops.len() * 5) * 32;
    }
    for leg in legs {
        let amount = if exact_out {
            &leg.quoted_output
        } else {
            &leg.quoted_input
        };
        data.extend(amount.to_be_bytes()?);
        data.extend(word(2 * 32)); // offset from the leg to its fixed-width hops
        data.extend(word(leg.hops.len() as u64));
        for hop in &leg.hops {
            for identity in [&hop.pool, &hop.token_in, &hop.token_out] {
                data.extend(address_word(identity)?);
            }
            data.extend(word(u64::from(hop.fee)));
            data.extend(word(u64::from(hop.v3)));
        }
    }
    Ok(data)
}

fn address_word(value: &str) -> Result<[u8; 32]> {
    let mut word = [0; 32];
    word[12..].copy_from_slice(&address(value)?);
    Ok(word)
}

fn word(value: u64) -> [u8; 32] {
    let mut word = [0; 32];
    word[24..].copy_from_slice(&value.to_be_bytes());
    word
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_exact_output_abi_preserves_leg_order_and_hop_boundaries() {
        let address = |id| format!("0x{id:040x}");
        let context = Context {
            chain_key: "evm:1".into(),
            caller: address(1),
            recipient: address(2),
            sell_token: address(3),
            buy_token: address(5),
            slippage_bps: 50,
            deadline_ms: 12_999,
        };
        let quantity = |n: u64| Amount(n.into());
        let hop = |pool, input, output, fee, v3| Hop {
            pool: address(pool),
            token_in: address(input),
            token_out: address(output),
            fee,
            v3,
        };
        let legs = [
            Leg {
                hops: vec![hop(6, 3, 4, 0, false), hop(7, 4, 5, 500, true)],
                quoted_input: quantity(100),
                quoted_output: quantity(55),
            },
            Leg {
                hops: vec![hop(8, 3, 5, 3_000, true)],
                quoted_input: quantity(90),
                quoted_output: quantity(39),
            },
        ];
        let data = encode(&context, true, &quantity(195), &legs).unwrap();
        assert_eq!(&data[..4], &[0xf2, 0x35, 0xbc, 0x71]);
        let parameter = |index: usize| &data[4 + index * 32..4 + (index + 1) * 32];
        assert_eq!(parameter(0), word(1));
        assert_eq!(parameter(4), word(195));
        assert_eq!(parameter(5), word(12));
        assert_eq!(parameter(6), word(224));
        assert_eq!(parameter(7), word(2));
        assert_eq!(parameter(8), word(64));
        assert_eq!(parameter(9), word(480));
        assert_eq!(parameter(10), word(55));
        assert_eq!(parameter(12), word(2));
        assert_eq!(parameter(17), word(0));
        assert_eq!(parameter(21), word(500));
        assert_eq!(parameter(22), word(1));
        assert_eq!(parameter(23), word(39));
    }
}
