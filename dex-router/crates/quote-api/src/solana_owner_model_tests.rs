use super::*;

const CHAIN: &str = "solana:localnet";

fn advance_model(snapshot: &mut Snapshot) {
    let reference = &mut snapshot.reference;
    reference.journal_seq += 1;
    let block = &mut reference.block;
    block.number_or_slot += 1;
    block.timestamp_ms += 1;
    block.parent_hash =
        std::mem::replace(&mut block.hash, format!("model-{}", reference.journal_seq));
    snapshot.pools[0].reserve0.0 += 1u64;
    snapshot.source = format!("model-source-{}", reference.journal_seq);
}

fn record(snapshot: &Snapshot) -> Record {
    Record {
        reference: snapshot.reference.clone(),
        kind: "BLOCK_COMMIT".into(),
        record_id: hash(&snapshot.reference).unwrap(),
        payload_hash: hash(&snapshot.pools).unwrap(),
        pools: snapshot.pools.clone(),
        normalized_facts: None,
    }
}

fn random(state: &mut u64, upper: u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state % upper
}

#[tokio::test]
async fn solana_http_publications_match_a_seeded_page_model() {
    let config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    let source = &config.config.journal.source_urls[0];
    let mut first: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/solana/baseline.json")).unwrap();
    first.reference.block.timestamp_ms = now_ms().saturating_sub(1_000);
    let mut pending_polls = 0;
    let mut tail_cases = 0;
    for seed in 0..500u64 {
        let mut state = seed ^ 0x7f4a_7c15_9e37_79b9;
        let page_size = 1 + random(&mut state, 20) as usize;
        let target_count = 1 + random(&mut state, 300) as usize;
        let tail_count = random(&mut state, 120) as usize;
        let with_barrier = random(&mut state, 4) == 0;
        let mut target = first.clone();
        let mut journal = Vec::new();
        for _ in 0..target_count {
            advance_model(&mut target);
            journal.push(record(&target));
        }
        let target_sequence = target.reference.journal_seq;
        let mut tail = target.clone();
        for _ in 0..tail_count {
            advance_model(&mut tail);
            journal.push(record(&tail));
        }
        if with_barrier {
            let mut barrier = tail.clone();
            barrier.reference.journal_seq += 1;
            journal.push(Record {
                reference: barrier.reference,
                kind: "ONLINE_SCOPE_REVOKED".into(),
                record_id: String::new(),
                payload_hash: hash(&barrier.pools).unwrap(),
                pools: barrier.pools,
                normalized_facts: None,
            });
        }
        let through = journal
            .last()
            .map_or(target_sequence, |record| record.reference.journal_seq);
        if through > target_sequence {
            tail_cases += 1;
        }
        let records = Arc::new(journal);
        let baseline = serde_json::to_vec(&target).unwrap();
        let mut api = Api::new(config.clone()).unwrap();
        api.owner_tls_client = Some(reqwest::Client::new());
        api.replica.install_baseline(first.clone()).unwrap();
        let records_for_owner = records.clone();
        api.owner_fixture = Some(Arc::new(move |request| {
            let url = request.url();
            if url.path().ends_with("/baseline") {
                return Ok(baseline.clone());
            }
            let after: u64 = url
                .query()
                .unwrap()
                .strip_prefix("after=")
                .unwrap()
                .parse()
                .unwrap();
            let page: Vec<_> = records_for_owner
                .iter()
                .filter(|record| record.reference.journal_seq > after)
                .take(page_size)
                .cloned()
                .collect();
            Ok(serde_json::to_vec(&page).unwrap())
        }));

        let mut model_cursor = first.reference.journal_seq;
        let mut model_floor = 0;
        let mut expected_ready = false;
        for poll in 0..=200 {
            let mut expected = "JOURNAL_PAGE_PENDING";
            for _ in 0..OWNER_PAGES_PER_POLL {
                let page: Vec<_> = records
                    .iter()
                    .filter(|record| record.reference.journal_seq > model_cursor)
                    .take(page_size)
                    .cloned()
                    .collect();
                if page.is_empty() {
                    break;
                }
                if let Some(barrier) = page.iter().find(|record| record.kind != "BLOCK_COMMIT") {
                    model_floor = model_floor.max(barrier.reference.journal_seq);
                    expected = "REANCHOR_REQUIRED";
                    break;
                }
                let last = page.last().unwrap().reference.journal_seq;
                if page
                    .iter()
                    .any(|record| record.reference.journal_seq == target_sequence)
                {
                    model_cursor = target_sequence;
                    expected = "OK";
                    break;
                }
                model_cursor = last.min(target_sequence);
            }
            let result = api.sync_source(source, CHAIN, None).await;
            match expected {
                "OK" => {
                    result.unwrap();
                    expected_ready = true;
                }
                code => {
                    assert_eq!(result.unwrap_err().0, code, "seed={seed} poll={poll}");
                    pending_polls += usize::from(code == "JOURNAL_PAGE_PENDING");
                }
            }
            let view = api.replica.diagnostic_view(CHAIN).unwrap();
            if expected_ready {
                assert_eq!(view.reference, target.reference);
                assert!(api.replica.view(CHAIN).is_ok());
                break;
            }
            if expected == "REANCHOR_REQUIRED" {
                assert!(api.replica.view(CHAIN).is_err());
                assert_eq!(
                    api.chain_sync[CHAIN]
                        .observed_revocation_seq
                        .load(Ordering::Acquire),
                    model_floor
                );
                break;
            }
            assert_eq!(view.reference, first.reference, "seed={seed} poll={poll}");
            assert!(api.replica.view(CHAIN).is_ok(), "seed={seed} poll={poll}");
        }
        assert!(
            expected_ready || with_barrier,
            "seed={seed} did not reach a terminal result"
        );
    }
    assert!(pending_polls > 0);
    assert!(tail_cases >= 375);
}
