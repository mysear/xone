//! Quote IDs own the entries. Prefer the latest reusable expiry for a request.
//! The index visits IDs in ascending order, so ties keep the smallest ID.
use super::*;
use std::{collections::BTreeSet, ops::Deref};

pub(super) type Hit = (String, Context, String, Arc<QuoteView>, u64, Arc<Value>, Option<Value>);
pub(super) type Lookup<T = Hit> = (T, Option<Arc<quote_refresh::State>>);

pub(super) struct QuoteCache<T> {
    entries: BTreeMap<String, T>,
    by_request: BTreeSet<(String, String)>,
    request_hash: fn(&T) -> &str,
}

impl<T> Deref for QuoteCache<T> {
    type Target = BTreeMap<String, T>;

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl<T> QuoteCache<T> {
    pub(super) fn new(request_hash: fn(&T) -> &str) -> Self {
        Self { entries: BTreeMap::new(), by_request: BTreeSet::new(), request_hash }
    }

    pub(super) fn same_request(&self, a: &T, b: &T) -> bool {
        (self.request_hash)(a) == (self.request_hash)(b)
    }

    pub(super) fn find(
        &self, hash: &str, expires: impl Fn(&T) -> u64, matches: impl Fn(&T) -> bool,
    ) -> Option<(&String, &T)> {
        let mut best = None;
        for (_, id) in self.by_request
            .range((hash.to_owned(), String::new())..)
            .take_while(|(request, _)| request == hash)
        {
            let entry = &self.entries[id];
            if best.is_none_or(|(_, previous)| expires(entry) > expires(previous)) && matches(entry) {
                best = Some((id, entry));
            }
        }
        best
    }

    // The request hash is immutable while indexed. Only evidence and expiry
    // may be updated in place; use insert to replace a quote.
    pub(super) fn get_mut(&mut self, id: &str) -> Option<&mut T> {
        self.entries.get_mut(id)
    }

    pub(super) fn insert(&mut self, id: String, value: T) -> Option<T> {
        let hash = (self.request_hash)(&value).to_owned();
        let old = self.entries.insert(id.clone(), value);
        if let Some(previous) = &old {
            self.by_request.remove(&((self.request_hash)(previous).to_owned(), id.clone()));
        }
        self.by_request.insert((hash, id));
        old
    }

    pub(super) fn remove(&mut self, id: &str) -> Option<T> {
        let (id, value) = self.entries.remove_entry(id)?;
        self.by_request.remove(&((self.request_hash)(&value).to_owned(), id));
        Some(value)
    }

    #[cfg(test)]
    pub(super) fn assert_index(&self) {
        let expected = self.entries.iter()
            .map(|(id, value)| ((self.request_hash)(value).to_owned(), id.clone()))
            .collect::<BTreeSet<_>>();
        assert_eq!(self.by_request, expected);
    }

    #[cfg(test)]
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.by_request.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_reusable_expiry_then_smallest_id() {
        let mut cache = QuoteCache::new(|_: &u64| "hash");
        for (id, expires) in [("a", 5), ("d", 10), ("c", 10), ("b", 12)] {
            cache.insert(id.into(), expires);
        }
        assert_eq!(cache.find("hash", |t| *t, |t| *t <= 10).unwrap().0, "c");
        assert_eq!(cache.find("hash", |t| *t, |_| true).unwrap().0, "b");
    }

    #[tokio::test]
    async fn hits_share_cached_responses_and_callers_get_independent_values() {
        let (mut config, snapshot, mut request) = cache_gc::tests::direct_v2_fixture();
        config.config.routing.quote_ttl_ms = 60_000;
        let api = Api::new(config).unwrap();
        api.replica.install_baseline(snapshot).unwrap();
        macro_rules! check {
            ($quote:ident, $cache:ident) => {{
                let input = || serde_json::from_value(request.clone()).unwrap();
                let first = api.$quote(input()).await.unwrap();
                let mut hit = api.$quote(input()).await.unwrap();
                let id = first["quoteId"].as_str().unwrap();
                assert_eq!(hit["quoteId"], id);
                hit["quality"] = Value::Null;
                let cache = api.$cache.lock().unwrap();
                let entry = &cache[id];
                let ((_, _, _, _, _, response, _), _) =
                    cache.lookup(&entry.request_hash, &entry.view, 0).unwrap();
                assert!(Arc::ptr_eq(&response, &entry.response));
                assert_eq!(*entry.response, first);
                assert_ne!(*entry.response, hit);
                first
            }};
        }
        let output = check!(quote_exact_out, exact_out_cache);
        request["kind"] = "EXACT_IN".into();
        request["sellAmount"] = output["requiredSellAmount"].clone();
        request.as_object_mut().unwrap().remove("buyAmount");
        request.as_object_mut().unwrap().remove("maxSellAmount");
        check!(quote, cache);
    }
}
