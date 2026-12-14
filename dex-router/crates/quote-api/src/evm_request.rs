use super::{Api, Instant, Value};
use serde::{de, Deserialize};
use xone_domain::{err, Result};
use xone_execution_preparation::evm_rpc::BaseSplitFees;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct V3SignedRequest {
    build_hash: String,
    transaction_hash: String,
    signed_transaction: String,
}

impl V3SignedRequest {
    // Only the result goes back to the caller. The freshly simulated template
    // (including its fee evidence) must match the original unsigned build.
    pub(super) fn verify(
        &self,
        tx: &xone_execution_plan::Transaction,
        build: &Value,
    ) -> Result<Value> {
        if build["buildHash"] != self.build_hash {
            return Err(err("V3_SIGNED_MISMATCH"));
        }
        let context = serde_json::from_value(build["transactionContext"].clone())
            .map_err(|_| err("V3_SIGNED_MISMATCH"))?;
        xone_simulation::op_transaction::authenticate_local_v3(
            tx,
            &context,
            &self.transaction_hash,
            &self.signed_transaction,
        )?;
        Ok(serde_json::json!({
            "quoteId":build["quoteId"], "buildHash":self.build_hash,
            "transactionHash":self.transaction_hash, "caller":tx.from,
            "signatureVerified":true, "submitted":false, "ready":false, "productionReady":false
        }))
    }

    pub(super) fn into_op(self) -> super::local_simulation::SignedOpRequest {
        super::local_simulation::SignedOpRequest {
            transaction_hash: self.transaction_hash,
            signed_wire: self.signed_transaction,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct SignedRequest {
    #[serde(deserialize_with = "object")]
    pub(super) fees: BaseSplitFees,
    pub(super) binding_hash: String,
    pub(super) transaction_hash: String,
    pub(super) signed_transaction: String,
    #[serde(default)]
    pub(super) persist_binding: bool,
}

impl SignedRequest {
    // Called only after the signed template, fees and cached quote have been
    // checked. Never serialize this request into the receipt journal.
    pub(super) fn register(
        &self,
        api: &Api,
        chain: &str,
        response: &Value,
        deadline: Instant,
        check: impl Fn() -> Result<()>,
    ) -> Result<()> {
        if !self.persist_binding {
            return Ok(());
        }
        let genesis = &api
            .config
            .config
            .chains
            .iter()
            .find(|c| c.key == chain)
            .ok_or_else(|| err("PREPARATION_RPC_NOT_CONFIGURED"))?
            .genesis_hash;
        let mut journal = api
            .receipts
            .as_ref()
            .ok_or_else(|| err("RECEIPT_JOURNAL_UNAVAILABLE"))?
            .lock()
            .map_err(|_| err("RECEIPT_LOCK"))?;
        if Instant::now() >= deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        check()?;
        journal.register_reviewed_build(chain, genesis, response)
    }
}

// The fields are optional by omission only. Reject explicit null and
// positional arrays while retaining duplicate-key checks on nested objects.
pub(super) fn optional_object<'de, T: Deserialize<'de>, D: de::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    object(deserializer).map(Some)
}

fn object<'de, T: Deserialize<'de>, D: de::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<T, D::Error> {
    struct Object<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an EVM request object")
        }

        fn visit_map<M: de::MapAccess<'de>>(
            self,
            map: M,
        ) -> std::result::Result<Self::Value, M::Error> {
            T::deserialize(de::value::MapAccessDeserializer::new(map))
        }
    }
    deserializer.deserialize_map(Object(std::marker::PhantomData))
}

#[cfg(test)]
mod tests {
    use super::super::BuildRequest;

    #[test]
    fn lfj_preflight_requires_unambiguous_fee_and_signature_objects() {
        let fees = r#"{"gasLimit":"600000","maxFeePerGas":"7","maxPriorityFeePerGas":"5"}"#;
        let latest = format!(r#"{{"checkLfjLatest":{fees}}}"#);
        let preflight = latest.replace("checkLfjLatest", "checkLfjPreflight");
        assert!(serde_json::from_str::<BuildRequest>(&preflight)
            .unwrap()
            .check_lfj_preflight
            .is_some());
        let signed = format!(
            r#"{{"checkLfjSigned":{{"fees":{fees},"bindingHash":"binding","transactionHash":"hash","signedTransaction":"wire"}}}}"#
        );
        assert!(serde_json::from_str::<BuildRequest>(&latest)
            .unwrap()
            .check_lfj_latest
            .is_some());
        assert!(serde_json::from_str::<BuildRequest>(&signed)
            .unwrap()
            .check_lfj_signed
            .is_some());
        for invalid in [
            preflight.replace(fees, "null"),
            preflight.replace(fees, r#"["600000","7","5"]"#),
            preflight.replace(r#""600000""#, r#""600000","gasLimit":"600001""#),
            latest.replace(fees, "null"),
            latest.replace(fees, r#"["600000","7","5"]"#),
            latest.replace(r#""600000""#, r#""600000","gasLimit":"600001""#),
            signed.replace(fees, "null"),
            signed.replace(fees, r#"["600000","7","5"]"#),
            signed.replace(r#""wire""#, r#""wire","signedTransaction":"other""#),
            signed.replace(r#""wire""#, r#""wire","persistBinding":null"#),
            signed.replace(
                r#""wire""#,
                r#""wire","persistBinding":false,"persistBinding":true"#,
            ),
            signed.replace(r#""wire""#, r#""wire","unexpected":true"#),
        ] {
            assert!(serde_json::from_str::<BuildRequest>(&invalid).is_err());
        }
    }
}
