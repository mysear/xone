//! History-owned, bounded inbox. Only approved pool addresses cross to the
//! online scheduler. Replaying an old hint after restart is safe and idempotent.
use super::*;
use serde_json::Value;

const INBOX: &[u8] = b"history/catalog-requests-v1";

#[derive(Default)]
pub(crate) struct CatalogSchedule {
    cursor: usize,
    ordinary_next: bool,
    requested: BTreeSet<usize>,
}

impl CatalogSchedule {
    pub(crate) fn next(
        &mut self,
        count: usize,
        request: impl FnOnce(&BTreeSet<usize>) -> Result<Option<usize>>,
        report: impl FnOnce(xone_domain::Error),
    ) -> Option<usize> {
        if count == 0 {
            return None;
        }
        if !self.ordinary_next {
            match request(&self.requested) {
                Ok(Some(index)) if index < count && self.requested.insert(index) => {
                    self.ordinary_next = true;
                    return Some(index);
                }
                Err(error) => report(error),
                _ => {}
            }
        }
        self.ordinary_next = false;
        let index = self.cursor;
        self.cursor = (index + 1) % count;
        Some(index)
    }
}

impl HistoryQueue {
    fn inbox(&self, db: &Store) -> Result<BTreeSet<String>> {
        let Some(bytes) = db.db.get(INBOX).map_err(|_| err("ROCKSDB_READ"))? else {
            return Ok(BTreeSet::new());
        };
        let mut requests: BTreeSet<String> =
            serde_json::from_slice(&bytes).map_err(|_| err("HISTORY_CATALOG_ENCODING"))?;
        // Configuration limits this set to at most 64 addresses.
        requests.retain(|id| self.catalog_targets.contains_key(id));
        Ok(requests)
    }

    pub(super) fn stage_catalog_requests(
        &self,
        db: &Store,
        batch: &mut WriteBatch,
        requests: BTreeSet<String>,
    ) -> Result<()> {
        if !requests.is_empty() {
            let mut pending = self.inbox(db)?;
            pending.extend(requests);
            batch.put(
                INBOX,
                serde_json::to_vec(&pending).map_err(|_| err("HISTORY_CATALOG_ENCODING"))?,
            );
        }
        Ok(())
    }

    pub(crate) fn catalog_request(&self, seen: &BTreeSet<usize>) -> Result<Option<usize>> {
        if self.catalog_targets.len() <= seen.len() {
            return Ok(None);
        }
        let db = match self.lock() {
            Err(error) if error.0 == "HISTORY_OWNER_BUSY" => return Ok(None),
            result => result?,
        };
        Ok(self
            .inbox(&db)?
            .iter()
            .filter_map(|id| self.catalog_targets.get(id).map(|entry| entry.0))
            .find(|index| !seen.contains(index)))
    }
}

fn creation(program: &str, data: &str) -> bool {
    let names: &[&str] = match program {
        crate::rpc::CPMM_PROGRAM => &["initialize", "initialize_with_permission"],
        crate::raydium_clmm::PROGRAM_ID => &["create_pool", "create_customizable_pool"],
        crate::orca::PROGRAM_ID => &[
            "initialize_pool",
            "initialize_pool_v2",
            "initialize_pool_with_adaptive_fee",
        ],
        _ => return false,
    };
    if !(8..=512).contains(&data.len()) {
        return false;
    }
    let Ok(bytes) = bs58::decode(data).into_vec() else {
        return false;
    };
    names
        .iter()
        .any(|name| bytes.starts_with(&Sha256::digest(format!("global:{name}"))[..8]))
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

pub(super) fn observe(
    targets: &BTreeMap<String, (usize, &'static str)>,
    tx: &Value,
    requests: &mut BTreeSet<String>,
) {
    let meta = &tx["meta"];
    if meta.get("err") != Some(&Value::Null) {
        return;
    }
    let message = &tx["transaction"]["message"];
    let loaded = &meta["loadedAddresses"];
    let key = |index: &Value| {
        let mut n = usize::try_from(index.as_u64()?).ok()?;
        for keys in [
            array(&message["accountKeys"]),
            array(&loaded["writable"]),
            array(&loaded["readonly"]),
        ] {
            if let Some(key) = keys.get(n) {
                return key.as_str();
            }
            n -= keys.len();
        }
        None
    };
    let inner = array(&meta["innerInstructions"])
        .iter()
        .flat_map(|group| array(&group["instructions"]));
    for instruction in array(&message["instructions"]).iter().chain(inner) {
        let Some(program) = key(&instruction["programIdIndex"]) else {
            continue;
        };
        // A hint can include an approved address touched by initialization.
        // Never infer a pool's actual identity or state from instruction data.
        for id in array(&instruction["accounts"]).iter().filter_map(key) {
            if targets.get(id).is_some_and(|target| target.1 == program)
                && instruction["data"]
                    .as_str()
                    .is_some_and(|data| creation(program, data))
            {
                requests.insert(id.to_owned());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn persisted_request_survives_restart_and_corrupt_inbox_does_not_block_polling() {
        let path = std::env::temp_dir().join(format!("xone-history-inbox-{}", std::process::id()));
        let open = || {
            let db = Store::open(&path, "chain-parser-rust", 1).unwrap();
            let registration = HistoryRegistration::new(
                "solana:test",
                "genesis",
                "rpc",
                true,
                HistoryLimits::default(),
            )
            .unwrap();
            let mut queue = HistoryQueue::open(Arc::new(Mutex::new(db)), registration).unwrap();
            queue.catalog_targets = Arc::new(BTreeMap::from([
                ("first".into(), (0, crate::rpc::CPMM_PROGRAM)),
                ("approved".into(), (1, crate::rpc::CPMM_PROGRAM)),
            ]));
            queue
        };
        {
            let queue = open();
            let db = queue.lock().unwrap();
            let mut batch = WriteBatch::default();
            queue
                .stage_catalog_requests(&db, &mut batch, BTreeSet::from(["approved".into()]))
                .unwrap();
            db.db.write(batch).unwrap();
        }
        let queue = open();
        let mut scheduler = CatalogSchedule::default();
        let request = |seen: &BTreeSet<usize>| queue.catalog_request(seen);
        assert_eq!(scheduler.next(2, request, |_| panic!()), Some(1));
        assert_eq!(scheduler.next(2, |_| panic!(), |_| panic!()), Some(0));
        assert_eq!(queue.catalog_request(&scheduler.requested).unwrap(), None);
        queue.lock().unwrap().db.put(INBOX, b"corrupt").unwrap();
        for expected in [1, 0] {
            let mut reported = false;
            assert_eq!(
                scheduler.next(2, request, |error| {
                    assert_eq!(error.0, "HISTORY_CATALOG_ENCODING");
                    reported = true;
                }),
                Some(expected)
            );
            assert!(reported);
        }
        drop(queue);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn successful_initializations_only_request_approved_addresses_including_cpi_and_alt() {
        for (program, name) in [
            (crate::rpc::CPMM_PROGRAM, "initialize"),
            (crate::raydium_clmm::PROGRAM_ID, "create_pool"),
            (crate::orca::PROGRAM_ID, "initialize_pool_v2"),
        ] {
            let targets = BTreeMap::from([("approved".to_owned(), (1, program))]);
            let data = bs58::encode(&Sha256::digest(format!("global:{name}"))[..8]).into_string();
            let ix = json!({"programIdIndex":0,"accounts":[1,2],"data":data});
            let mut tx = json!({
                "transaction":{"message":{"accountKeys":[program,"unknown"],"instructions":[]}},
                "meta":{"err":null,"loadedAddresses":{"writable":["approved"]},
                        "innerInstructions":[{"instructions":[ix]}]}
            });
            let mut requests = BTreeSet::new();
            observe(&targets, &tx, &mut requests);
            assert_eq!(requests, BTreeSet::from(["approved".to_owned()]));
            tx["meta"]["innerInstructions"] = json!([]);
            tx["transaction"]["message"]["instructions"] = json!([ix]);
            requests.clear();
            observe(&targets, &tx, &mut requests);
            assert_eq!(requests.len(), 1);
            requests.clear();
            tx["meta"]["err"] = json!("failed");
            observe(&targets, &tx, &mut requests);
            tx["meta"]["err"] = Value::Null;
            tx["transaction"]["message"]["instructions"][0]["data"] = json!("11111111");
            observe(&targets, &tx, &mut requests);
            assert!(requests.is_empty());
        }
    }
}
