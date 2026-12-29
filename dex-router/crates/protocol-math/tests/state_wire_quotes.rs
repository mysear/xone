use serde_json::Value;
use xone_domain::{Amount, Pool};
use xone_protocol_math::{quote_exact_in, quote_exact_out};

fn roundtrip(mut pool: Pool) -> Pool {
    if let Some(state) = pool.trident_constant_product.take() {
        pool.trident_constant_product = Some(
            xone_domain::trident::TridentState::from_proto(state.to_proto().unwrap()).unwrap(),
        );
    }
    if let Some(state) = pool.meteora.take() {
        pool.meteora = Some(
            xone_domain::meteora::MeteoraState::from_proto(state.to_proto().unwrap()).unwrap(),
        );
    }
    if let Some(state) = pool.pump.take() {
        pool.pump =
            Some(xone_domain::pump::PumpState::from_proto(state.to_proto().unwrap()).unwrap());
    }
    pool
}

fn load(path: &str, case: usize) -> Pool {
    let value: Value =
        serde_json::from_str(include_str!("../../../test/contracts/pump-exact-out.json")).unwrap();
    match path {
        "bonding" => serde_json::from_value(value["cases"][case]["pool"].clone()).unwrap(),
        "amm" => {
            let value: Value = serde_json::from_str(include_str!(
                "../../../test/contracts/pump-amm-sell-target.json"
            ))
            .unwrap();
            serde_json::from_value(value["cases"][case]["pool"].clone()).unwrap()
        }
        "meteora" => {
            let value: Value =
                serde_json::from_str(include_str!("../../../test/contracts/meteora-mm-edge.json"))
                    .unwrap();
            serde_json::from_value(value["cases"][case]["pool"].clone()).unwrap()
        }
        "trident" => {
            let value: Value = serde_json::from_str(include_str!("../../../../integration/test/source/deployment-catalog/evidence/polygon-trident-pool-98426733.json")).unwrap();
            serde_json::from_value(value["pool"].clone()).unwrap()
        }
        _ => unreachable!(),
    }
}

fn value_in(pool: &Pool, amount: &Amount, zero: bool) -> Result<Value, String> {
    quote_exact_in(pool, amount, zero)
        .map(|q| serde_json::to_value(q).unwrap())
        .map_err(|e| e.0)
}

fn value_out(pool: &Pool, amount: &Amount, zero: bool) -> Result<Value, String> {
    quote_exact_out(pool, amount, zero)
        .map(|q| serde_json::to_value(q).unwrap())
        .map_err(|e| e.0)
}

fn compare(path: &str, case: usize, min_in: usize, min_out: usize) {
    let original = load(path, case);
    let decoded = roundtrip(original.clone());
    let mut success_in = 0;
    let mut success_out = 0;
    for n in 1..=40u64 {
        let amount: Amount = n.to_string().parse().unwrap();
        for zero in [false, true] {
            let before = value_in(&original, &amount, zero);
            let after = value_in(&decoded, &amount, zero);
            assert_eq!(before, after, "{path} exact-in n={n} zero={zero}");
            if before.is_ok() {
                success_in += 1;
            }
            let before = value_out(&original, &amount, zero);
            let after = value_out(&decoded, &amount, zero);
            assert_eq!(before, after, "{path} exact-out n={n} zero={zero}");
            if before.is_ok() {
                success_out += 1;
            }
        }
    }
    assert!(
        success_in >= min_in,
        "{path} exact-in successes {success_in}"
    );
    assert!(
        success_out >= min_out,
        "{path} exact-out successes {success_out}"
    );
}

#[test]
fn state_wire_quotes_match_for_trident_and_meteora() {
    compare("trident", 0, 5, 5);
    compare("meteora", 0, 5, 5);
}

#[test]
fn state_wire_quotes_match_for_pump_bonding_and_amm() {
    compare("bonding", 0, 5, 5);
    compare("amm", 1, 5, 5);
}
