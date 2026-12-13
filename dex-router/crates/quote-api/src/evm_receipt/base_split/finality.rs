//! Bound both the evidence and the ancestry walked for each finalized tag.
use super::{
    err, json, quantity_u64, rpc, verify_header, Api, Checkpoint, Result, Value, BASE, DISAGREE,
};
use std::collections::{BTreeMap, BTreeSet};

const LIMIT: &str = "EVM_NODE_RECEIPT_BODY_LIMIT";

#[derive(Clone, Copy)]
pub(super) struct Budget(Option<usize>);

impl Budget {
    pub(super) fn new(strict: bool) -> Self {
        Self(strict.then_some(16 * 1024 * 1024))
    }

    fn charge(&mut self, bytes: usize) -> Result<()> {
        if let Some(remaining) = &mut self.0 {
            *remaining = remaining.checked_sub(bytes).ok_or_else(|| err(LIMIT))?;
        }
        Ok(())
    }

    pub(super) async fn checkpoint(&mut self, api: &Api, at: &str) -> Result<Checkpoint> {
        let block = rpc(api, BASE, "eth_getBlockByNumber", json!([at, false])).await?;
        if self.0.is_some() {
            self.charge(serde_json::to_vec(&block).map_err(|_| err(DISAGREE))?.len())?;
        }
        verify_header(&block).map_err(|_| err(DISAGREE))?;
        Checkpoint::from_verified_header(&block)
    }

    pub(super) async fn canonical(&mut self, api: &Api, height: u64) -> Result<Checkpoint> {
        let point = self.checkpoint(api, &format!("0x{height:x}")).await?;
        if point.height != height {
            return Err(err(DISAGREE));
        }
        Ok(point)
    }

    // Read every intermediate header. A child must name the exact preceding
    // Base block, including its two-second slot, even if both RPCs agree.
    async fn extend(
        &mut self,
        api: &Api,
        path: &mut BTreeMap<u64, Checkpoint>,
        tip: &Checkpoint,
    ) -> Result<()> {
        let anchor = *path.first_key_value().ok_or_else(|| err(DISAGREE))?.0;
        let (&start, previous) = path.last_key_value().ok_or_else(|| err(DISAGREE))?;
        if tip.height < start || (tip.height == start && tip != previous) {
            return Err(err(DISAGREE));
        }
        if tip.height - anchor > 64 {
            return Err(err(LIMIT));
        }
        for parent_height in start..tip.height {
            let height = parent_height + 1;
            let child = if height == tip.height {
                tip.clone()
            } else {
                self.canonical(api, height).await?
            };
            let parent = &path[&parent_height];
            parent.check_link(&child)?;
            if parent.timestamp.checked_add(2) != Some(child.timestamp) {
                return Err(err(DISAGREE));
            }
            path.insert(height, child);
        }
        Ok(())
    }

    async fn path(
        mut self,
        api: &Api,
        target: &Checkpoint,
        tip: &Checkpoint,
        common: u64,
    ) -> Result<BTreeMap<u64, Checkpoint>> {
        let mut path = BTreeMap::from([(target.height, target.clone())]);
        self.extend(api, &mut path, tip).await?;
        // An advancing tag must still descend from the initial tag. Pin the
        // initial common height so neither endpoint can move the goalpost.
        let latest = self.checkpoint(api, "finalized").await?;
        self.extend(api, &mut path, &latest).await?;
        for height in BTreeSet::from([target.height, common, tip.height, latest.height]) {
            if self.canonical(api, height).await? != path[&height] {
                return Err(err(DISAGREE));
            }
        }
        Ok(path)
    }
}

#[test]
fn only_strict_finality_limits_cumulative_evidence_to_sixteen_mib() {
    let mib = 1024 * 1024;
    let mut strict = Budget::new(true);
    strict.charge(9 * mib).unwrap();
    strict.charge(7 * mib).unwrap();
    assert_eq!(strict.charge(1).unwrap_err().0, LIMIT);

    let mut ordinary = Budget::new(false);
    ordinary.charge(16 * mib).unwrap();
    ordinary.charge(1).unwrap();
}

pub(super) async fn verify(
    [api, witness]: [&Api; 2],
    [primary, secondary]: [&Checkpoint; 2],
    [left, right]: [Budget; 2],
    target: Checkpoint,
    pinned: Option<&Value>,
) -> Result<()> {
    let common = primary.height.min(secondary.height);
    if common < target.height {
        return Err(err(DISAGREE));
    }
    let (a, b) = tokio::try_join!(
        left.path(api, &target, primary, common),
        right.path(witness, &target, secondary, common),
    )?;
    if a.values().zip(b.values()).any(|(x, y)| x != y) {
        return Err(err(DISAGREE));
    }
    if let Some(old) = pinned {
        let height = quantity_u64(&old["blockNumber"]).map_err(|_| err(DISAGREE))?;
        if height > common
            || !a
                .get(&height)
                .is_some_and(|point| old["blockHash"] == point.hash)
        {
            return Err(err(DISAGREE));
        }
    }
    Ok(())
}
