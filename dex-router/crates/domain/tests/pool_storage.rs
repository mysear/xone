use xone_domain::{hash, Pool, PoolData};

const FIXTURE: &str = include_str!("../../../test/contracts/v3-state.json");

#[test]
fn shared_pool_detaches_on_first_nested_change() {
    let original: Pool = serde_json::from_str(FIXTURE).unwrap();
    let mut changed = original.clone();
    assert!(original.shares_storage(&changed));
    assert_eq!(original.storage_id(), changed.storage_id());
    let count = original.v3.as_ref().unwrap().ticks.len();
    changed.v3.as_mut().unwrap().ticks.pop().unwrap();
    assert_eq!(original.v3.as_ref().unwrap().ticks.len(), count);
    assert_eq!(changed.v3.as_ref().unwrap().ticks.len(), count - 1);
    assert!(!original.shares_storage(&changed));
    let detached = changed.storage_id();
    changed.token0.clear();
    assert_eq!(detached, changed.storage_id());
    original.validate().unwrap();
}

#[test]
fn allocation_identity_is_excluded_from_encoding_and_hash() {
    let data: PoolData = serde_json::from_str(FIXTURE).unwrap();
    let pool: Pool = serde_json::from_str(FIXTURE).unwrap();
    assert_eq!(
        serde_json::to_vec(&data).unwrap(),
        serde_json::to_vec(&pool).unwrap()
    );
    assert_eq!(hash(&data).unwrap(), hash(&pool).unwrap());
    let independent = Pool::from(data);
    assert_eq!(pool, independent);
    assert!(!pool.shares_storage(&independent));
    let mut value = serde_json::to_value(pool).unwrap();
    value["unknown"] = true.into();
    assert!(serde_json::from_value::<Pool>(value).is_err());
}
