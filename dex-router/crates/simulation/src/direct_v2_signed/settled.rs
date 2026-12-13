//! Successful single-pair execution in a single-transaction block. The caller
//! authenticates the headers, state reads, and poolFees() getter at the parent.
//! The plan and pool are independently re-bound to the retained preparation.
use super::{reverted::ExecutionEvidence, verify_inner, AllowanceMode, Checked, Review, Verified};
use revm::primitives::{alloy_primitives::logs_bloom, keccak256, Address, Log};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use xone_domain::{err, hash, protocols::validate_address, Amount, Pool, Result};
use xone_execution_plan::{
    direct_v2::{bind, Executor},
    ordered_v2::SplitPlan,
};

const MISMATCH: &str = "DIRECT_V2_SETTLEMENT_MISMATCH";

#[derive(Deserialize)]
pub struct SettlementEvidence {
    plan: SplitPlan,
    pool: Pool,
    executor_sha256: String,
    fee_recipient: Option<String>,
    #[serde(flatten)]
    execution: ExecutionEvidence,
}

#[derive(Serialize)]
pub struct Settled {
    #[serde(flatten)]
    pub fees: Verified,
    pub status: &'static str,
    pub spent: Amount,
    pub received: Amount,
    /// Unused plan limit, independent of wallet balance and approval.
    pub unused_budget: Amount,
    pub remaining_allowance: Amount,
    pub payer_balance_after: Amount,
    pub recipient_balance_after: Amount,
    /// Input moved out of the pair, zero for Pancake's retained fee.
    pub pool_fee: Amount,
    pub native_debit: Amount,
    pub debit_scope: &'static str,
}

pub fn verify_settlement(review: &Review, evidence: &SettlementEvidence) -> Result<Settled> {
    let checked = verify_inner(review, false)?;
    evidence
        .reconcile(review, checked)
        .map_err(|_| err(MISMATCH))
}

impl SettlementEvidence {
    fn reconcile(&self, review: &Review, checked: Checked) -> Result<Settled> {
        let execution = &self.execution;
        execution.validate(review, &checked)?;
        let prepared = &checked.prepared;
        let tx = prepared.transaction.as_ref().ok_or_else(|| err(MISMATCH))?;
        let funding = &review.preparation.funding;
        let (ctx, snapshot, budget) = match &self.plan {
            SplitPlan::ExactIn(p) => (&p.context, &p.snapshot, &p.allocation.sell_amount),
            SplitPlan::ExactOut(p) => (&p.context, &p.snapshot, &p.allocation.input_budget),
        };
        let executor = Executor {
            chain_key: format!("evm:{}", tx.chain_id),
            target: tx.to.clone(),
            code_sha256: self.executor_sha256.clone(),
        };
        let pool = &self.pool;
        let bound = bind(
            &self.plan,
            std::slice::from_ref(pool),
            &executor,
            review
                .block_time
                .checked_mul(1000)
                .ok_or_else(|| err(MISMATCH))?,
        )?;
        if bound.plan_hash != prepared.plan_hash
            || bound.binding_hash != prepared.binding_hash
            || bound.transaction.from != tx.from
            || bound.transaction.data != tx.data
            || bound.amount_in != prepared.required_input
            || hash(snapshot)? != prepared.snapshot_hash
            || ctx.sell_token != funding.sell_token
            || budget < &bound.amount_in
            || execution.receipt["status"] != "0x1"
        {
            return Err(err(MISMATCH));
        }

        let spent = bound.amount_in;
        let received = bound.amount_out;
        let unused_budget = Amount(&budget.0 - &spent.0);
        let pancake = tx.chain_id == 56;
        let zero = Amount::zero();
        let pool_fee = if pancake {
            zero.clone()
        } else {
            if pool.fee_denominator != 10_000 || pool.fee_numerator >= pool.fee_denominator {
                return Err(err(MISMATCH));
            }
            Amount(&spent.0 * pool.fee_numerator / pool.fee_denominator)
        };
        let (before, after) = (&execution.before, &execution.after);
        let forward = ctx.sell_token == pool.token0;
        let ordered = |a, b| if forward { [a, b] } else { [b, a] };
        // The pair receives the full input before transferring any fee.
        let credited = Amount::checked(&before.pool_in.0 + &spent.0)?;
        // Only an admitted runtime may leave a max approval untouched.
        // All finite allowances are consumed even on that runtime.
        let allowance_debit = match checked.fees.allowance_mode {
            AllowanceMode::PreserveMax if funding.allowance.to_be_bytes()? == [0xff; 32] => &zero,
            _ => &spent,
        };
        if before.native != funding.native_balance
            || before.payer != funding.token_balance
            || before.allowance != funding.allowance
            || ordered(&before.pool_in, &before.pool_out) != [&pool.reserve0, &pool.reserve1]
            || before.payer.0 != &after.payer.0 + &spent.0
            || before.allowance.0 != &after.allowance.0 + &allowance_debit.0
            || after.recipient.0 != &before.recipient.0 + &received.0
            || after.held_in != before.held_in
            || after.held_out != before.held_out
            || credited.0 != &after.pool_in.0 + &pool_fee.0
            || before.pool_out.0 != &after.pool_out.0 + &received.0
        {
            return Err(err(MISMATCH));
        }
        let pair = &pool.pool_id;
        let sell = &ctx.sell_token;
        let buy = &ctx.buy_token;
        let recipient = &ctx.recipient;
        let transfer = "Transfer(address,address,uint256)";
        let mut logs = vec![event(sell, transfer, &[&tx.from, pair], &[&spent])?];
        if checked.policy.emits_transfer_from_approval(tx.chain_id) {
            logs.push(event(
                sell,
                "Approval(address,address,uint256)",
                &[&tx.from, &tx.to],
                &[&after.allowance],
            )?);
        }
        logs.push(event(buy, transfer, &[pair, recipient], &[&received])?);
        if let Some(target) = &self.fee_recipient {
            if pancake || [pair, sell, buy, recipient, &tx.from, &tx.to].contains(&target) {
                return Err(err(MISMATCH));
            }
            address(target)?;
            if pool_fee != zero {
                logs.push(event(sell, transfer, &[pair, target], &[&pool_fee])?);
                logs.push(event(
                    pair,
                    "Fees(address,uint256,uint256)",
                    &[&tx.to],
                    &ordered(&pool_fee, &zero),
                )?);
            }
        } else if !pancake {
            return Err(err(MISMATCH));
        }
        let (sync, swap) = if pancake {
            if after.pool_in.0.bits() > 112 || after.pool_out.0.bits() > 112 {
                return Err(err(MISMATCH));
            }
            (
                "Sync(uint112,uint112)",
                "Swap(address,uint256,uint256,uint256,uint256,address)",
            )
        } else {
            (
                "Sync(uint256,uint256)",
                "Swap(address,address,uint256,uint256,uint256,uint256)",
            )
        };
        logs.push(event(
            pair,
            sync,
            &[],
            &ordered(&after.pool_in, &after.pool_out),
        )?);
        let [in0, in1] = ordered(&spent, &zero);
        let [out0, out1] = ordered(&zero, &received);
        logs.push(event(
            pair,
            swap,
            &[&tx.to, recipient],
            &[in0, in1, out0, out1],
        )?);
        verify_logs(&execution.receipt, &logs)?;
        Ok(Settled {
            native_debit: checked.fees.execution_fee.clone(),
            debit_scope: "ISOLATED_EXECUTION_FEE_ONLY",
            fees: checked.fees,
            status: "SETTLED",
            spent,
            received,
            unused_budget,
            remaining_allowance: after.allowance.clone(),
            payer_balance_after: after.payer.clone(),
            recipient_balance_after: after.recipient.clone(),
            pool_fee,
        })
    }
}

fn address(text: &str) -> Result<Address> {
    validate_address(text)?;
    text.parse::<Address>()
        .ok()
        .filter(|a| *a != Address::ZERO)
        .ok_or_else(|| err(MISMATCH))
}

fn event(emitter: &str, signature: &str, indexed: &[&str], words: &[&Amount]) -> Result<Log> {
    let mut topics = vec![keccak256(signature.as_bytes())];
    for account in indexed {
        topics.push(address(account)?.into_word());
    }
    let mut data = Vec::with_capacity(32 * words.len());
    for word in words {
        data.extend(word.to_be_bytes()?);
    }
    Log::new(address(emitter)?, topics, data.into()).ok_or_else(|| err(MISMATCH))
}

fn verify_logs(receipt: &Value, expected: &[Log]) -> Result<()> {
    let logs = receipt["logs"].as_array().ok_or_else(|| err(MISMATCH))?;
    if logs.len() != expected.len()
        || receipt["logsBloom"] != format!("{:#x}", logs_bloom(expected))
    {
        return Err(err(MISMATCH));
    }
    for (i, (actual, log)) in logs.iter().zip(expected).enumerate() {
        let topics: Vec<_> = log
            .data
            .topics()
            .iter()
            .map(|t| format!("{t:#x}"))
            .collect();
        if actual["blockHash"] != receipt["blockHash"]
            || actual["blockNumber"] != receipt["blockNumber"]
            || actual["transactionHash"] != receipt["transactionHash"]
            || actual["transactionIndex"] != receipt["transactionIndex"]
            || actual["logIndex"] != format!("0x{i:x}")
            || actual.get("removed").is_some_and(|v| v != false)
            || actual["address"] != format!("{:#x}", log.address)
            || actual["topics"] != json!(topics)
            || actual["data"] != format!("0x{}", hex::encode(&log.data.data))
        {
            return Err(err(MISMATCH));
        }
    }
    Ok(())
}
