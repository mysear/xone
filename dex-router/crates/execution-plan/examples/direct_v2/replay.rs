//! Local VM helpers only. Never mutate a committed grid row or treat its
//! plan hash as authority to spend from the temporary wallet.
use serde_json::Value;
use xone_domain::Snapshot;
use xone_execution_plan::{
    build,
    direct_v2::{bind, BoundSwap, Executor},
    exact_out,
    ordered_v2::SplitPlan,
};

pub fn replay_caller(args: &[String]) -> Result<Option<&str>, &'static str> {
    match args {
        [] => Ok(None),
        [flag, caller] if flag == "--replay-caller" => {
            xone_domain::protocols::validate_address(caller)
                .map_err(|_| "INVALID_REPLAY_CALLER")?;
            Ok(Some(caller))
        }
        _ => Err("expected optional --replay-caller address"),
    }
}

pub fn replan(
    original: &SplitPlan,
    snapshot: &Snapshot,
    executor: &Executor,
    quote: &Value,
    caller: &str,
) -> Result<(SplitPlan, BoundSwap, BoundSwap), &'static str> {
    let bind_at_snapshot = |plan: &SplitPlan| {
        bind(
            plan,
            &snapshot.pools,
            executor,
            snapshot.reference.block.timestamp_ms,
        )
        .map_err(|_| "INVALID_REPLAY_BINDING")
    };
    let archived = bind_at_snapshot(original)?;
    if archived.transaction.from == caller
        || quote["planHash"] != archived.plan_hash
        || quote["consumedIn"] != archived.amount_in.to_string()
        || quote["grossBuyAmount"] != archived.amount_out.to_string()
    {
        return Err("REPLAY_ORIGINAL_MISMATCH");
    }
    let rebuilt = match original {
        SplitPlan::ExactIn(p) => {
            let mut context = p.context.clone();
            context.caller = caller.to_owned();
            build(
                &context,
                &p.allocation,
                &p.snapshot,
                &p.economic_policy_hash,
            )
            .map(SplitPlan::ExactIn)
        }
        SplitPlan::ExactOut(p) => {
            let mut context = p.context.clone();
            context.caller = caller.to_owned();
            exact_out::build(
                &context,
                &p.allocation,
                &p.snapshot,
                &p.economic_policy_hash,
            )
            .map(SplitPlan::ExactOut)
        }
    }
    .map_err(|_| "INVALID_REPLAY_PLAN")?;
    // Binding replays the full allocation with the new sender. Even if the
    // next adapter uses sender-dependent pricing, this fixture must fail closed.
    let rebound = bind_at_snapshot(&rebuilt)?;
    if rebound.plan_hash == archived.plan_hash
        || rebound.binding_hash == archived.binding_hash
        || rebound.amount_in != archived.amount_in
        || rebound.amount_out != archived.amount_out
        || rebound.transaction.from != caller
        || rebound.transaction.data != archived.transaction.data
        || rebound.transaction.to != archived.transaction.to
        || rebound.pool_state_hash != archived.pool_state_hash
    {
        return Err("REPLAY_REBIND_MISMATCH");
    }
    Ok((rebuilt, rebound, archived))
}
