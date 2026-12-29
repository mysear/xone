//! The public mode selects the existing engine before hashing or caching.
use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Candidate {
    mode: String,
    chain_key: String,
    sell_token: String,
    buy_token: String,
    #[serde(default)]
    caller: String,
    #[serde(default)]
    recipient: String,
    slippage_bps: u16,
    verification: String,
    state_policy: Option<StatePolicy>,
    constraints: Option<Constraints>,
    // Pass all remaining fields to the amount schema. Deserializing directly
    // from the body preserves duplicate keys, unlike conversion through Value.
    #[serde(flatten)]
    amounts: Amounts,
}

#[derive(Deserialize)]
#[serde(untagged, rename_all_fields = "camelCase", deny_unknown_fields)]
enum Amounts {
    ExactIn {
        sell_amount: Amount,
    },
    ExactOut {
        buy_amount: Amount,
        max_sell_amount: Amount,
    },
}

pub(super) async fn quote(
    State(api): State<Api>,
    headers: HeaderMap,
    body: Bytes,
) -> std::result::Result<Json<Value>, HttpError> {
    quote_metrics::respond(
        &api,
        &headers,
        &body,
        quote_metrics::Endpoint::Unified,
        |r: &Candidate| {
            (
                &r.chain_key,
                &r.mode,
                &r.verification,
                r.constraints.as_ref(),
            )
        },
        |request, admission| dispatch(&api, request, admission),
    )
    .await
}

async fn dispatch(
    api: &Api,
    request: Candidate,
    admission: Admission<'_>,
) -> std::result::Result<Json<Value>, HttpError> {
    let Candidate {
        mode,
        chain_key,
        sell_token,
        buy_token,
        caller,
        recipient,
        slippage_bps,
        verification,
        state_policy,
        constraints,
        amounts,
    } = request;
    // Never fall through to the addressless estimate branch on this endpoint.
    for address in [&caller, &recipient] {
        if address.trim().is_empty() {
            return Err(failure(err("QUOTE_ADDRESSES_REQUIRED")));
        }
        if chain_key.starts_with("evm:")
            && (address == xone_domain::singleton::ZERO_ADDRESS
                || xone_domain::protocols::validate_address(address).is_err())
        {
            return Err(failure(err("INVALID_REQUEST")));
        }
    }
    match (mode.as_str(), amounts) {
        ("EXACT_IN", Amounts::ExactIn { sell_amount }) => {
            let request = QuoteRequest {
                chain_key,
                kind: mode,
                sell_token,
                buy_token,
                sell_amount,
                caller,
                recipient,
                slippage_bps,
                verification,
                state_policy,
                constraints,
            };
            respond_exact_in(api, request, admission).await
        }
        (
            "EXACT_OUT",
            Amounts::ExactOut {
                buy_amount,
                max_sell_amount,
            },
        ) => {
            let request = ExactOutRequest {
                chain_key,
                kind: mode,
                sell_token,
                buy_token,
                buy_amount,
                max_sell_amount,
                caller,
                recipient,
                slippage_bps,
                verification,
                state_policy,
                constraints,
            };
            exact_out::respond_exact_out(api, request, admission).await
        }
        _ => Err(failure(err("INVALID_REQUEST"))),
    }
}
