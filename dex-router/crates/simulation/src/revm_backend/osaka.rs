//! Mainnet blob schedules and EIP-7918 transition for Osaka and its BPO forks.
use revm::primitives::{BlobExcessGasAndPrice, U256, BLOB_BASE_FEE_UPDATE_FRACTION_ELECTRA};

pub(crate) const MAINNET_OSAKA: u64 = 1_764_798_551;
pub(crate) const MAINNET_PRAGUE: u64 = 1_746_612_311;
const MAINNET_BPO1: u64 = 1_765_290_071;
const MAINNET_BPO2: u64 = 1_767_747_671;
const BLOB_GAS: u64 = 1 << 17;

pub(crate) struct BlobSchedule {
    target: u64,
    maximum: u64,
    update_fraction: u64,
}

impl BlobSchedule {
    pub(crate) fn at(timestamp: u64) -> Option<Self> {
        let (target, maximum, update_fraction) = match timestamp {
            MAINNET_BPO2.. => (14, 21, 11_684_671),
            MAINNET_BPO1.. => (10, 15, 8_346_193),
            MAINNET_OSAKA.. => (6, 9, BLOB_BASE_FEE_UPDATE_FRACTION_ELECTRA),
            _ => return None,
        };
        Some(Self {
            target,
            maximum,
            update_fraction,
        })
    }

    pub(crate) fn parent_at(timestamp: u64) -> Option<Self> {
        Self::at(timestamp).or_else(|| {
            (timestamp >= MAINNET_PRAGUE).then_some(Self {
                target: 6,
                maximum: 9,
                update_fraction: BLOB_BASE_FEE_UPDATE_FRACTION_ELECTRA,
            })
        })
    }

    pub(crate) fn admits_blob_gas(&self, used: u64) -> bool {
        used.is_multiple_of(BLOB_GAS) && used <= self.maximum * BLOB_GAS
    }

    pub(crate) fn context(&self, excess: u64) -> Option<BlobExcessGasAndPrice> {
        super::execute::blob_context_with_fraction(excess, self.update_fraction)
    }

    pub(crate) fn child_excess(
        &self,
        parent_excess: u64,
        parent_used: u64,
        parent_base_fee: U256,
    ) -> Option<u64> {
        let total = parent_excess.checked_add(parent_used)?;
        let target_gas = self.target * BLOB_GAS;
        if total < target_gas {
            return Some(0);
        }
        // At a BPO boundary the child's schedule also prices the parent's excess.
        let price = U256::from(self.context(parent_excess)?.blob_gasprice);
        if parent_base_fee > price * U256::from(16) {
            let scaled = parent_used.checked_mul(self.maximum - self.target)? / self.maximum;
            parent_excess.checked_add(scaled)
        } else {
            Some(total - target_gas)
        }
    }
}

#[test]
fn bpo_transitions_price_parent_excess_with_the_child_schedule() {
    let osaka = BlobSchedule::at(MAINNET_BPO1 - 1).unwrap();
    let bpo1 = BlobSchedule::at(MAINNET_BPO1).unwrap();
    let bpo2 = BlobSchedule::at(MAINNET_BPO2).unwrap();
    assert!(osaka.admits_blob_gas(9 * BLOB_GAS));
    assert!(!osaka.admits_blob_gas(10 * BLOB_GAS));
    assert!(bpo1.admits_blob_gas(15 * BLOB_GAS));
    assert!(!bpo1.admits_blob_gas(16 * BLOB_GAS));
    assert!(bpo2.admits_blob_gas(21 * BLOB_GAS));
    assert!(!bpo2.admits_blob_gas(21 * BLOB_GAS + 1));

    let price = bpo2.context(4 * 11_684_671).unwrap().blob_gasprice;
    assert_eq!(price, 54);
    let parent_excess = BLOB_GAS;
    let parent_used = 9 * BLOB_GAS;
    assert_eq!(bpo1.child_excess(parent_excess, parent_used, U256::from(16)), Some(0));
    assert_eq!(bpo1.child_excess(parent_excess, parent_used, U256::from(17)), Some(4 * BLOB_GAS));
    assert_eq!(bpo2.child_excess(parent_excess, parent_used, U256::MAX), Some(0));
}
