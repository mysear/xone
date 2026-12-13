//! Recover wallet submissions by signature from the durable intent journal.
//! Refresh only observes the chain. It never replays a signed transaction.
use super::*;
use axum::extract::Request;

const INVALID: &str = "INVALID_RECEIPT_REQUEST";

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PageRequest {
    chain_key: String,
    #[serde(default, deserialize_with = "cursor")]
    after: Option<String>,
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default = "active_default")]
    active_only: bool,
    #[serde(default)]
    refresh: bool,
}

fn cursor<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<String>, D::Error> {
    let signature = String::deserialize(d)?;
    if signature.len() > 88
        || !bs58::decode(&signature)
            .into_vec()
            .is_ok_and(|v| v.len() == 64)
    {
        return Err(serde::de::Error::custom(INVALID));
    }
    Ok(Some(signature))
}

fn default_limit() -> usize {
    10
}

fn active_default() -> bool {
    true
}

// Never include a transport error or a journal path in another row's response.
fn refresh_error(code: &str) -> &str {
    match code {
        "TRANSACTION_RPC_UNAVAILABLE"
        | "TRANSACTION_RPC_INVALID"
        | "TRANSACTION_RPC_LIMIT"
        | "PREPARATION_WRONG_CHAIN"
        | "PREPARATION_RPC_SOURCE_CHANGED"
        | "PREPARATION_RPC_SOURCE_INVALID"
        | "PREPARATION_RPC_NOT_CONFIGURED"
        | "RECEIPT_STALE_RPC"
        | "RECEIPT_WITNESS_MISMATCH"
        | "RECEIPT_WITNESS_UNAVAILABLE"
        | "RECEIPT_WITNESS_NOT_DISTINCT"
        | "RECEIPT_META_MISSING"
        | "RECEIPT_JOURNAL_UNAVAILABLE"
        | "RECEIPT_JOURNAL_LIMIT" => code,
        _ => "SOLANA_RECEIPT_REFRESH_FAILED",
    }
}

pub(crate) async fn page(
    State(api): State<Api>,
    headers: HeaderMap,
    request: Request,
) -> std::result::Result<Json<Value>, HttpError> {
    let deadline =
        Instant::now() + Duration::from_millis(api.config.config.simulation.timeout_ms.min(60_000));
    api.admit_admin(&headers, Bucket::Simulation)?;
    let req: PageRequest = read_execution_request(&api, request, deadline, INVALID).await?;
    if !req.chain_key.starts_with("solana:")
        || !(1..=50).contains(&req.limit)
        || (req.refresh && req.limit > 10)
    {
        return Err(failure(err(INVALID)));
    }
    let chain = api
        .config
        .config
        .chains
        .iter()
        .find(|c| c.key == req.chain_key)
        .ok_or_else(|| failure(err("CHAIN_NOT_FOUND")))?;
    let (rows, more) = {
        let journal = journal(&api)
            .map_err(failure)?
            .lock()
            .map_err(|_| failure(err("RECEIPT_LOCK")))?;
        journal.require_healthy().map_err(failure)?;
        journal.solana_page(
            &req.chain_key,
            &chain.genesis_hash,
            req.after.as_deref(),
            req.limit,
            req.active_only,
        )
    };
    let next = rows.last().filter(|_| more).map(|row| &row.signature);
    let mut remaining = if req.refresh {
        rows.iter().filter(|row| should_refresh(&api, row)).count()
    } else {
        0
    };
    let _permit = if remaining > 0 {
        Some(
            api.permits
                .clone()
                .try_acquire_owned()
                .map_err(|_| failure(err("RATE_LIMITED")))?,
        )
    } else {
        None
    };
    let mut items = Vec::with_capacity(rows.len());
    let mut charged = true;
    for row in &rows {
        if !req.refresh || !should_refresh(&api, row) {
            items.push(json!({"receipt":row.public()}));
            continue;
        }
        // Split unused time among outstanding RPC reads. The first read is
        // covered by request admission. Failed reads retain the page snapshot.
        let now = Instant::now();
        let share = deadline.saturating_duration_since(now) / remaining as u32;
        remaining -= 1;
        if share.is_zero() {
            items.push(json!({"receipt":row.public(),"error":"SIMULATION_TIMEOUT"}));
            continue;
        }
        if !charged {
            if let Err(error) = api.admit_admin(&headers, Bucket::Simulation) {
                if error.status != StatusCode::TOO_MANY_REQUESTS {
                    return Err(error);
                }
                items.push(json!({"receipt":row.public(),"error":"RATE_LIMITED"}));
                continue;
            }
        }
        charged = false;
        items.push(
            match tokio::time::timeout_at((now + share).into(), refresh(&api, row)).await {
                Ok(Ok(current)) => json!({"receipt":current.public()}),
                Ok(Err(error)) => json!({"receipt":row.public(),"error":refresh_error(&error.0)}),
                Err(_) => json!({"receipt":row.public(),"error":"SIMULATION_TIMEOUT"}),
            },
        );
    }
    Ok(Json(
        json!({"chainKey":req.chain_key,"items":items,"nextAfter":next,"productionReady":false}),
    ))
}
