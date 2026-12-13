use super::{
    bad, evm_native_cost, json, keccak256, quantity, quantity_u64, receipt_bytes, receipt_hex,
    Amount, Result, Value, FACTORY, ROUTER, ZERO_ADDRESS,
};
use xone_execution_plan::pancake_v3::DEPLOYER;
use xone_execution_preparation::evm::intrinsic_gas_lower_bound;
use xone_simulation::{lfj_settlement::v3_swap_deltas, op_transaction::authenticate_evm_user};

// Same PoolAddress.POOL_INIT_CODE_HASH as the single-pool plan.
const INIT_HASH: &str = "6ce8eb472fa82df5469c6ab6d485f17c3ad13c8cd7af59b3d4a8026c5ce0f7e2";

pub(super) struct Swap {
    exact_out: bool,
    pub(super) payer: String,
    pub(super) recipient: String,
    pub(super) pool: String,
    pub(super) sell_token: String,
    pub(super) buy_token: String,
    pub(super) fee_tier: u64,
    input_limit: Amount,
    output_limit: Amount,
    pub(super) deadline: u64,
    pub(super) nonce: u64,
    pub(super) gas_limit: u64,
    pub(super) max_fee_per_gas: Amount,
    pub(super) max_priority_fee_per_gas: Amount,
    pub(super) intrinsic: u64,
}

fn address(data: &[u8]) -> Result<String> {
    if data[..12] != [0; 12] || data[12..] == [0; 20] {
        return Err(bad());
    }
    Ok(format!("0x{}", hex::encode(&data[12..])))
}

fn pool_address(a: &[u8], b: &[u8], fee: &[u8]) -> Result<String> {
    let seed = if a < b { [a, b, fee] } else { [b, a, fee] };
    let mut packed = vec![0xff];
    packed.extend(hex::decode(&DEPLOYER[2..]).map_err(|_| bad())?);
    packed.extend(keccak256(&seed.concat()));
    packed.extend(hex::decode(INIT_HASH).map_err(|_| bad())?);
    Ok(format!("0x{}", hex::encode(&keccak256(&packed)[12..])))
}

pub(super) fn authenticate(hash: &str, raw: &Value, tx: &Value) -> Result<Swap> {
    let wire = receipt_hex(raw)?;
    if wire.len() > 1024
        || tx["hash"] != hash
        || tx["chainId"] != "0x38"
        || tx["type"] != "0x2"
        || tx["value"] != "0x0"
        || tx["to"] != ROUTER
        || tx["accessList"] != json!([])
    {
        return Err(bad());
    }
    let user = authenticate_evm_user(
        56,
        receipt_bytes::<32>(&tx["hash"])?.into(),
        receipt_bytes::<20>(&tx["from"])?.into(),
        &hex::decode(wire).map_err(|_| bad())?,
        512,
    )?;
    let env = user.environment();
    let payer = format!("{:#x}", env.caller);
    let input = format!("0x{}", hex::encode(&env.data));
    let intrinsic = intrinsic_gas_lower_bound(&input)?;
    let nonce = env.nonce.ok_or_else(bad)?;
    let gas_limit = env.gas_limit;
    let max_fee_per_gas = Amount::from_be_bytes(&env.gas_price.to_be_bytes::<32>())?;
    let max_priority_fee_per_gas =
        Amount::from_be_bytes(&env.gas_priority_fee.ok_or_else(bad)?.to_be_bytes::<32>())?;
    if user.transaction_type() != 2
        || !env.value.is_zero()
        || !env.access_list.is_empty()
        || format!("{:#x}", env.transact_to.to().ok_or_else(bad)?) != ROUTER
        || tx["from"] != payer
        || tx["input"] != input
        || env.data.len() != 4 + 8 * 32
        || gas_limit < intrinsic
        || quantity_u64(&tx["nonce"])? != nonce
        || quantity_u64(&tx["gas"])? != gas_limit
        || quantity(&tx["maxFeePerGas"])? != max_fee_per_gas
        || quantity(&tx["maxPriorityFeePerGas"])? != max_priority_fee_per_gas
    {
        return Err(bad());
    }
    evm_native_cost::reserve(gas_limit, &max_fee_per_gas)?;
    let exact_out = match &env.data[..4] {
        [0xdb, 0x3e, 0x21, 0x98] => true,
        [0x41, 0x4b, 0xf3, 0x89] => false,
        _ => return Err(bad()),
    };
    let fields = &env.data[4..];
    let word = |i: usize| &fields[i * 32..(i + 1) * 32];
    let sell_token = address(word(0))?;
    let buy_token = address(word(1))?;
    let recipient = address(word(3))?;
    let pool = pool_address(word(0), word(1), word(2))?;
    let fee_tier = u64::try_from(Amount::from_be_bytes(word(2))?.0).map_err(|_| bad())?;
    let deadline = u64::try_from(Amount::from_be_bytes(word(4))?.0).map_err(|_| bad())?;
    let input_limit = Amount::from_be_bytes(word(if exact_out { 6 } else { 5 }))?;
    let output_limit = Amount::from_be_bytes(word(if exact_out { 5 } else { 6 }))?;
    let excluded = [ZERO_ADDRESS, ROUTER, DEPLOYER, FACTORY, pool.as_str()];
    if sell_token == buy_token
        || [&sell_token, &buy_token, &payer, &recipient]
            .iter()
            .any(|s| excluded.contains(&s.as_str()))
        || [&payer, &recipient]
            .iter()
            .any(|s| *s == &sell_token || *s == &buy_token)
        || fee_tier >= 1_000_000
        || deadline == 0
        || word(7) != [0; 32]
        || !(1..=255).contains(&input_limit.0.bits())
        || !(1..=255).contains(&output_limit.0.bits())
    {
        return Err(bad());
    }
    Ok(Swap {
        exact_out,
        payer,
        recipient,
        pool,
        sell_token,
        buy_token,
        fee_tier,
        input_limit,
        output_limit,
        deadline,
        nonce,
        gas_limit,
        max_fee_per_gas,
        max_priority_fee_per_gas,
        intrinsic,
    })
}

fn event(log: &Value, contract: &str, sig: &str, first: &str, second: &str) -> Result<()> {
    let topic = |a: &str| format!("0x{:0>64}", &a[2..]);
    if log["address"] != contract
        || log["topics"]
            != json!([
                format!("0x{}", hex::encode(keccak256(sig.as_bytes()))),
                topic(first),
                topic(second)
            ])
    {
        return Err(bad());
    }
    Ok(())
}

impl Swap {
    pub(super) fn summary(&self) -> Value {
        json!({"kind":if self.exact_out{"EXACT_OUT"}else{"EXACT_IN"},"payer":self.payer,"recipient":self.recipient,
 "pool":self.pool,"sellToken":self.sell_token,"buyToken":self.buy_token,
 "feeTier":self.fee_tier.to_string(),"inputLimit":self.input_limit,"outputLimit":self.output_limit,
 "deadline":self.deadline.to_string(),"nonce":self.nonce.to_string(),"gasLimit":self.gas_limit.to_string(),
 "maxFeePerGas":self.max_fee_per_gas,"maxPriorityFeePerGas":self.max_priority_fee_per_gas})
    }

    pub(super) fn events(
        &self,
        receipt: &Value,
        logs: &[Value],
    ) -> Result<(Amount, Amount, Option<Amount>)> {
        // Strict direct ERC20 path. Extra calls, fees, and composite settlements
        // are outside this observer's supported scope.
        // Some ERC20 implementations emit the remaining allowance when
        // transferFrom consumes it. It is not a second transfer.
        let (output, input, swap, remaining) = match logs {
            [output, input, swap] => (output, input, swap, None),
            [output, a, b, swap] => {
                let approval = "Approval(address,address,uint256)";
                let (allowance, input) = if a["topics"][0]
                    == format!("0x{}", hex::encode(keccak256(approval.as_bytes())))
                {
                    (a, b)
                } else {
                    (b, a)
                };
                event(allowance, &self.sell_token, approval, &self.payer, ROUTER)?;
                let amount = Amount::from_be_bytes(&receipt_bytes::<32>(&allowance["data"])?)?;
                (output, input, swap, Some(amount))
            }
            _ => return Err(bad()),
        };
        let first = quantity_u64(&output["logIndex"])?;
        if receipt["transactionIndex"] == "0x0" && first != 0 {
            return Err(bad());
        }
        for (n, log) in logs.iter().enumerate() {
            if log["removed"] != false
                || first.checked_add(n as u64) != Some(quantity_u64(&log["logIndex"])?)
                || [
                    "blockHash",
                    "blockNumber",
                    "transactionHash",
                    "transactionIndex",
                ]
                .iter()
                .any(|k| log[*k] != receipt[*k])
            {
                return Err(bad());
            }
        }
        let transfer = "Transfer(address,address,uint256)";
        event(
            output,
            &self.buy_token,
            transfer,
            &self.pool,
            &self.recipient,
        )?;
        event(input, &self.sell_token, transfer, &self.payer, &self.pool)?;
        event(
            swap,
            &self.pool,
            "Swap(address,address,int256,int256,uint160,uint128,int24,uint128,uint128)",
            ROUTER,
            &self.recipient,
        )?;
        let raw = receipt_bytes::<224>(&swap["data"])?;
        let zero_for_one = self.sell_token < self.buy_token;
        let (spent, received) =
            v3_swap_deltas(raw[..160].try_into().map_err(|_| bad())?, zero_for_one)?;
        let (fee0, fee1) = (&raw[160..192], &raw[192..]);
        let (fee_in, fee_out) = if zero_for_one {
            (fee0, fee1)
        } else {
            (fee1, fee0)
        };
        if fee_out != [0; 32]
            || fee_in[..16] != [0; 16]
            || Amount::from_be_bytes(fee_in)? > spent
            || receipt_bytes::<32>(&input["data"])? != spent.to_be_bytes()?
            || receipt_bytes::<32>(&output["data"])? != received.to_be_bytes()?
            || (self.exact_out && (spent > self.input_limit || received != self.output_limit))
            || (!self.exact_out && (spent != self.input_limit || received < self.output_limit))
        {
            return Err(bad());
        }
        Ok((spent, received, remaining))
    }
}
