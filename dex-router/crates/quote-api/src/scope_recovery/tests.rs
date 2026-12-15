use super::*;
use crate::{cache_gc::tests::direct_v2_fixture, evm_snapshot::CHAIN};
use tokio::net::TcpListener;
use tonic::{
    transport::{Endpoint, Server},
    Request, Response, Status,
};
use xone_domain::{
    wire::{
        self,
        state_control_server::{StateControl, StateControlServer},
    },
    wire_conversion::ref_to_proto,
};

struct Owner {
    anchor: wire::SnapshotRef,
    reply: wire::StateScopeResult,
    writes: Arc<AtomicU64>,
    reads: Arc<AtomicU64>,
    failure: Option<Status>,
    stale_recheck: bool,
}

fn authorized<T>(req: &Request<T>) -> bool {
    req.metadata()
        .get("authorization")
        .and_then(|s| s.to_str().ok())
        == Some("Bearer scope-test")
}

#[tonic::async_trait]
impl StateControl for Owner {
    async fn get_checkpoint(
        &self,
        _: Request<wire::StateChainRequest>,
    ) -> std::result::Result<Response<wire::OwnerBootstrap>, Status> {
        Err(Status::unimplemented("no checkpoint"))
    }

    async fn get_watermark(
        &self,
        req: Request<wire::StateChainRequest>,
    ) -> std::result::Result<Response<wire::StateWatermark>, Status> {
        if !authorized(&req) || req.get_ref().chain_key != CHAIN {
            return Err(Status::permission_denied("watermark"));
        }
        let mut anchor = self.anchor.clone();
        if self.reads.fetch_add(1, Ordering::SeqCst) > 0 && self.stale_recheck {
            anchor.journal_seq += 1;
        }
        Ok(Response::new(wire::StateWatermark {
            reference: Some(anchor),
            ..Default::default()
        }))
    }

    async fn ensure_pool_scope(
        &self,
        req: Request<wire::StateScopeRequest>,
    ) -> std::result::Result<Response<wire::StateScopeResult>, Status> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        let r = req.get_ref();
        if !authorized(&req)
            || r.chain_key != CHAIN
            || r.expected_reference.as_ref() != Some(&self.anchor)
            || r.expected_online_generation != self.anchor.online_generation
            || r.pool_ids != self.reply.pool_ids
            || !(1..=5000).contains(&r.budget_ms)
        {
            return Err(Status::invalid_argument("request"));
        }
        if let Some(failure) = &self.failure {
            return Err(failure.clone());
        }
        Ok(Response::new(self.reply.clone()))
    }
}

struct Fixture {
    api: Api,
    target: Snapshot,
    request: Value,
    writes: Arc<AtomicU64>,
    reads: Arc<AtomicU64>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn fixture(modify: impl FnOnce(&mut Owner)) -> Fixture {
    fixture_with_scope(false, modify).await
}

const DEFERRED: &str = "0x0000000000000000000000000000000000000077";

async fn fixture_with_scope(healthy_direct: bool, modify: impl FnOnce(&mut Owner)) -> Fixture {
    let (mut config, mut target, request) = direct_v2_fixture();
    let mut initial = target.clone();
    let pos = initial
        .pools
        .iter()
        .position(|pool| request["sellToken"] == pool.token0 && request["buyToken"] == pool.token1)
        .unwrap();
    let pool = initial.pools.remove(pos);
    let missing = if healthy_direct {
        initial.pools.insert(pos, pool.clone());
        DEFERRED
    } else {
        pool.pool_id.as_str()
    };
    initial.reference.scope_hash = xone_domain::scope_hash(&initial.pools).unwrap();
    target.reference.journal_seq += 1;
    target.reference.online_generation += 1;
    let anchor = ref_to_proto(&initial.reference).unwrap();
    let writes = Arc::new(AtomicU64::new(0));
    let reads = Arc::new(AtomicU64::new(0));
    let mut owner = Owner {
        anchor: anchor.clone(),
        reply: wire::StateScopeResult {
            accepted_reference: Some(anchor),
            reference: Some(ref_to_proto(&target.reference).unwrap()),
            pool_ids: vec![missing.into()],
            ..Default::default()
        },
        writes: writes.clone(),
        reads: reads.clone(),
        failure: None,
        stale_recheck: false,
    };
    modify(&mut owner);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let incoming = stream::unfold(listener, |listener| async move {
        let socket = listener.accept().await.map(|(socket, _)| socket);
        Some((socket, listener))
    });
    let server = tokio::spawn(async move {
        Server::builder()
            .add_service(StateControlServer::new(owner))
            .serve_with_incoming(incoming)
            .await
            .unwrap()
    });

    let pair = pool.v2.as_ref().unwrap();
    config
        .config
        .chains
        .iter_mut()
        .find(|c| c.key == CHAIN)
        .unwrap()
        .pools = vec![
        serde_json::from_value(json!({"id":missing,"protocol":pool.protocol,
            "token0":pool.token0,"token1":pool.token1,
            "fee_numerator":pool.fee_numerator,"fee_denominator":pool.fee_denominator,
            "v2":{"expected_factory":pair.factory,"expected_code_sha256":pair.code_sha256},
            "program_id":"","accounts":[]}))
        .unwrap(),
    ];
    config.config.journal.request_timeout_ms = 5000;
    config
        .config
        .journal
        .source_auth_tokens
        .insert(url.clone(), "scope-test".into());
    // Inject a cleartext loopback endpoint only in this isolated unit fixture.
    // The production constructor still requires mutually authenticated TLS.
    let mut api = Api::with_quote_view_budget(
        config,
        QuoteViewBudget {
            per_chain_views: 1,
            ..Default::default()
        },
    )
    .unwrap();
    Arc::make_mut(&mut api.config)
        .config
        .journal
        .state_control_sources
        .insert(url.clone(), url.clone());
    api.scope_recovery = Arc::new(catalog(&api.config));
    api.owner_state_control
        .insert(url.clone(), Endpoint::from_shared(url).unwrap());
    api.replica.install_baseline(initial).unwrap();
    Fixture {
        api,
        target,
        request,
        writes,
        reads,
        server,
    }
}

#[tokio::test]
async fn exact_in_estimate_and_funded_exact_out_share_one_write_until_local_apply() {
    let f = fixture(|_| {}).await;
    let sell = serde_json::from_value(json!({"chainKey":CHAIN, "kind":"EXACT_IN",
        "sellToken":f.request["sellToken"], "buyToken":f.request["buyToken"],
        "sellAmount":f.request["buyAmount"], "slippageBps":50,"verification":"FAST"}))
    .unwrap();
    let out: ExactOutRequest = serde_json::from_value(f.request.clone()).unwrap();
    let apply = async {
        let scope = &f.api.scope_recovery[CHAIN];
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let active = scope.active.lock().unwrap().upgrade();
                if active
                    .as_ref()
                    .is_some_and(|flight| flight.receipt.borrow().is_some())
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            scope.waiters.available_permits() + 2,
            f.api.config.config.api.quote_concurrency
        );
        assert_eq!(f.writes.load(Ordering::SeqCst), 1);
        assert_ne!(
            f.api.replica.view(CHAIN).unwrap().reference,
            f.target.reference
        );
        f.api.replica.install_baseline(f.target.clone()).unwrap();
    };
    let (estimate, funded, ()) = tokio::join!(f.api.quote(sell), f.api.quote_exact_out(out), apply);
    estimate.unwrap();
    assert!(funded.unwrap()["quoteId"].is_string());
    assert_eq!(f.writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn stale_watermark_never_writes_and_wrong_receipt_never_quotes() {
    for mismatch in 0..5 {
        let f = fixture(|owner| match mismatch {
            0 => owner.anchor.owner_assignment_version += 1,
            1 => owner.reply.accepted_reference = None,
            2 => owner.reply.reference.as_mut().unwrap().canonical_epoch += 1,
            3 => owner.reply.reference.as_mut().unwrap().writer_epoch += 1,
            _ => {
                owner
                    .reply
                    .reference
                    .as_mut()
                    .unwrap()
                    .block
                    .as_mut()
                    .unwrap()
                    .number_or_slot += 10
            }
        })
        .await;
        let out = serde_json::from_value(f.request.clone()).unwrap();
        assert_eq!(
            f.api.quote_exact_out(out).await.unwrap_err().0,
            "CHAIN_NOT_READY"
        );
        assert_eq!(f.writes.load(Ordering::SeqCst), u64::from(mismatch != 0));
        assert_ne!(
            f.api.replica.view(CHAIN).unwrap().reference,
            f.target.reference
        );
    }
}

#[tokio::test]
async fn retained_scope_requires_same_owner_confirmation_even_on_cache_hits() {
    let f = fixture_with_scope(true, |owner| {
        owner.failure = Some(Status::unavailable("POOL_SCOPE_RETAINED"));
    })
    .await;
    for n in 1..=2 {
        let out = serde_json::from_value(f.request.clone()).unwrap();
        let quote = f.api.quote_exact_out(out).await.unwrap();
        assert_eq!(
            quote["quality"]["scopeRecovery"],
            json!({
                "status":"POOL_SCOPE_RETAINED","excludedPoolIds":[DEFERRED]
            })
        );
        let cache = f.api.exact_out_cache.lock().unwrap();
        assert_eq!(
            cache[quote["quoteId"].as_str().unwrap()].response["quality"]["scopeRecovery"],
            quote["quality"]["scopeRecovery"]
        );
        assert_eq!(f.reads.load(Ordering::SeqCst), n * 2);
        assert_eq!(f.writes.load(Ordering::SeqCst), n);
    }
}

#[tokio::test]
async fn ambiguous_failure_changed_watermark_and_absent_route_fail_closed() {
    for scenario in 0..4 {
        let f = fixture_with_scope(scenario != 3, |owner| {
            owner.failure = Some(match scenario {
                0 => Status::unavailable("POOL_SCOPE_RETAINED_OTHER"),
                1 => Status::aborted("POOL_SCOPE_RETAINED"),
                _ => Status::unavailable("POOL_SCOPE_RETAINED"),
            });
            owner.stale_recheck = scenario == 2;
        })
        .await;
        let out = serde_json::from_value(f.request.clone()).unwrap();
        assert_eq!(
            f.api.quote_exact_out(out).await.unwrap_err().0,
            "CHAIN_NOT_READY"
        );
        assert_eq!(
            f.reads.load(Ordering::SeqCst),
            if scenario >= 2 { 2 } else { 1 }
        );
        assert!(f.api.exact_out_cache.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn clipped_scope_keeps_other_budget_reasons_and_never_claims_no_route() {
    let mut quality = json!({"budgetExhausted":true,"budgetReasons":["CANDIDATE_LIMIT"]});
    Quality {
        truncated: true,
        ..Default::default()
    }
    .publish(&mut quality);
    assert_eq!(
        quality["budgetReasons"],
        json!(["CANDIDATE_LIMIT", "SCOPE_SEARCH_LIMIT"])
    );
    let f = fixture(|_| {}).await;
    let (mut budget, _) = estimate::routing_limits(&f.api.config.config.routing, None).unwrap();
    budget.max_expansions = 0;
    let pair = (
        f.request["sellToken"].as_str().unwrap(),
        f.request["buyToken"].as_str().unwrap(),
        budget,
    );
    let result = f
        .api
        .quote_with_current_view(
            CHAIN,
            Admission::Admin,
            Some(pair),
            |_, _, scope| async move {
                assert!(scope.truncated);
                Err(err("NO_ROUTE"))
            },
        )
        .await;
    assert_eq!(result.unwrap_err().0, "BUDGET_EXHAUSTED");
    assert_eq!(f.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn leader_cancellation_wakes_followers_and_releases_only_this_flight() {
    let f = fixture(|_| {}).await;
    let scope = &f.api.scope_recovery[CHAIN];
    let anchor = &f.target.reference;
    let (leader, tx) = scope.join(anchor, vec!["a".into()]).unwrap();
    let (follower, none) = scope.join(anchor, vec!["a".into()]).unwrap();
    assert!(none.is_none());
    assert!(scope.join(anchor, vec!["b".into()]).is_err());
    let mut other = anchor.clone();
    other.writer_epoch += 1;
    assert!(scope.join(&other, vec!["a".into()]).is_err());
    drop(leader);
    drop(tx);
    assert!(follower.receipt.clone().changed().await.is_err());
    drop(follower);
    assert!(scope.join(&other, vec!["b".into()]).unwrap().1.is_some());
}
