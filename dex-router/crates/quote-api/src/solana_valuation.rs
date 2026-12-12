//! A quote pins one configured, signed price to its finalized Solana block.
use crate::transaction_economics::{quoted_price_identity, read_price_book};
use serde_json::{json, Value};
use xone_config::ConfigSnapshot;
use xone_domain::{err, hash, Amount, BlockRef, Result};
use xone_execution_preparation::native_valuation::{
    convert_ratio_ceil, AuthorizedPrice, PriceAnchor, PriceBook,
};

pub(crate) struct QuotePrice {
    anchor: PriceAnchor,
    price: AuthorizedPrice,
    book_hash: String,
    at_ms: u64,
}

impl QuotePrice {
    pub(crate) fn load(
        config: &ConfigSnapshot,
        block: &BlockRef,
        token: &str,
        quote_expires_ms: u64,
    ) -> Result<Self> {
        let policy = config
            .config
            .simulation
            .solana_native_valuation
            .as_ref()
            .ok_or_else(|| err("SOLANA_CANDIDATE_TOKEN_VALUATION_UNAVAILABLE"))?;
        let chain = config
            .config
            .chains
            .iter()
            .find(|chain| chain.key == block.chain_key)
            .ok_or_else(|| err("NATIVE_VALUATION_ANCHOR"))?;
        let anchor = price_anchor(block, &chain.genesis_hash);
        let book = read_price_book(&config.resolve(&policy.observations_file))?;
        let at_ms = xone_observability::now_ms();
        Self::authorize(
            &book,
            &policy.policies,
            anchor,
            token,
            at_ms,
            quote_expires_ms.max(at_ms),
        )
    }

    fn authorize(
        book: &PriceBook,
        policies: &[xone_domain::native_valuation::PricePolicy],
        anchor: PriceAnchor,
        token: &str,
        at_ms: u64,
        required_at_ms: u64,
    ) -> Result<Self> {
        let mut selected = None;
        for (signed, price) in book.prices.iter().zip(book.authorize(policies)?) {
            let observed = &signed.observation.anchor;
            if price.token() == token
                && observed.chain_key == anchor.chain_key
                && observed.genesis_hash == anchor.genesis_hash
            {
                price.validate_at(&anchor, at_ms)?;
                price.validate_at(&anchor, required_at_ms)?;
                selected = Some(price);
            }
        }
        Ok(Self {
            anchor,
            price: selected.ok_or_else(|| err("SOLANA_CANDIDATE_TOKEN_VALUATION_UNAVAILABLE"))?,
            book_hash: hash(book)?,
            at_ms,
        })
    }

    pub(crate) fn fee_evidence(&self, fee: &Amount) -> Result<Value> {
        let converted = self.price.convert_cost(fee, &self.anchor, self.at_ms)?;
        let mut ratios = self.price.evidence();
        ratios["priceTimePolicy"] = "QUOTE_TIME_WITH_FINALIZED_BANK_ANCHOR".into();
        Ok(
            json!({"feeTokenAtoms":converted,"priceBookHash":self.book_hash,
            "publicationRevision":self.price.publication_revision(),"pricedAtMs":self.at_ms,
            "ratios":ratios}),
        )
    }

    pub(crate) fn identity(&self) -> (&str, u64) {
        (&self.book_hash, self.price.publication_revision())
    }
}

pub(crate) fn ranked_publication(quote: &Value) -> Option<&Value> {
    let ranking = &quote["quality"]["costRanking"];
    (ranking["version"] == "xone-solana-candidate-execution-costs/1"
        && ranking["costAdjustmentApplied"] == true).then_some(ranking)
}

pub(crate) fn check_publication(config: &ConfigSnapshot, publication: &Value) -> Result<()> {
    let Some(expected) = quoted_price_identity(publication)? else {
        return Ok(());
    };
    let policy = config.config.simulation.solana_native_valuation.as_ref()
        .ok_or_else(|| err("SOLANA_CANDIDATE_TOKEN_VALUATION_UNAVAILABLE"))?;
    let book = read_price_book(&config.resolve(&policy.observations_file))?;
    require_publication(&book, expected)
}

pub(crate) fn bind_preparation(config: &ConfigSnapshot, quote: &Value, result: &mut Value) -> Result<()> {
    if let Some(publication) = ranked_publication(quote) {
        if let Some((book, revision)) = quoted_price_identity(publication)? {
            check_publication(config, publication)?;
            result["feeValuationPublication"] =
                json!({"priceBookHash":book,"publicationRevision":revision});
        }
    }
    Ok(())
}

fn require_publication(book: &PriceBook, expected: (&str, u64)) -> Result<()> {
    if hash(book)? != expected.0
        || book.prices.first().map(|signed| signed.observation.publication_revision) != Some(expected.1)
    {
        return Err(err("NATIVE_VALUATION_QUOTE_PRICE_CHANGED"));
    }
    Ok(())
}

fn price_anchor(block: &BlockRef, genesis: &str) -> PriceAnchor {
    PriceAnchor {
        chain_key: block.chain_key.clone(),
        genesis_hash: genesis.to_owned(),
        block_number: block.number_or_slot,
        block_hash: block.hash.clone(),
        parent_hash: block.parent_hash.clone(),
        timestamp_ms: block.timestamp_ms,
    }
}

pub(crate) fn audit(
    valuation: &Value,
    fee: &Amount,
    token: &str,
    block: &BlockRef,
    genesis: &str,
    deadline_ms: u64,
) -> Result<Amount> {
    let bad = || err("SOLANA_CANDIDATE_COST_VALUATION_BINDING");
    let ratios = &valuation["ratios"];
    let at = valuation["pricedAtMs"].as_u64().ok_or_else(bad)?;
    let revision = match ratios.get("publicationRevision") {
        None => 0, // Legacy signed observations omit revision zero.
        Some(value) => value.as_u64().ok_or_else(bad)?,
    };
    if ratios["token"] != token
        || ratios["anchor"] != json!(price_anchor(block, genesis))
        || ratios["authority"] != "CONFIGURED_ORACLE_SIGNER_QUORUM"
        || ratios["priceTimePolicy"] != "QUOTE_TIME_WITH_FINALIZED_BANK_ANCHOR"
        || ratios["observedAtMs"]
            .as_u64()
            .is_none_or(|t| t > block.timestamp_ms)
        || ratios["validUntilMs"].as_u64().is_none_or(|t| t <= deadline_ms.max(at))
        || at < block.timestamp_ms
        || valuation["priceBookHash"]
            .as_str()
            .is_none_or(|id| !xone_domain::native_valuation::canonical_hex(id, 32))
        || valuation["publicationRevision"].as_u64() != Some(revision)
    {
        return Err(bad());
    }
    let number = |field| ratios[field].as_str().ok_or_else(bad)?.parse::<Amount>();
    let amount = convert_ratio_ceil(fee, &number("tokenAtoms")?, &number("nativeAtoms")?)?;
    if valuation["feeTokenAtoms"] != amount.to_string() {
        return Err(bad());
    }
    Ok(amount)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use xone_domain::{meteora, native_valuation::PricePolicy};
    use xone_execution_preparation::native_valuation::{
        signing_message, PriceObservation, PriceSignature, SignedPrice,
    };

    #[test]
    fn signed_solana_rate_reconciles_ceil_fee_only_at_its_bank() {
        let key = |byte| meteora::key(&[byte; 32], 0);
        let token = key(4);
        let genesis = key(1);
        let block = BlockRef {
            chain_key: "solana:localnet".into(),
            number_or_slot: 231,
            hash: key(2),
            parent_hash: key(3),
            timestamp_ms: 10_000,
        };
        let keys = [
            Ed25519KeyPair::from_seed_unchecked(&[11; 32]).unwrap(),
            Ed25519KeyPair::from_seed_unchecked(&[12; 32]).unwrap(),
        ];
        let policy = PricePolicy {
            source_id: "test-quorum".into(),
            chain_key: block.chain_key.clone(),
            genesis_hash: genesis.clone(),
            token: token.clone(),
            signers: keys
                .iter()
                .enumerate()
                .map(|(i, k)| (i.to_string(), hex::encode(k.public_key().as_ref())))
                .collect(),
            threshold: 2,
            max_age_ms: 1_000,
            max_validity_ms: 1_500,
            market_feed: None,
        };
        let anchor = price_anchor(&block, &genesis);
        let observation = PriceObservation {
            schema_version: 1,
            publication_revision: 5,
            policy_hash: policy.identity().unwrap(),
            anchor: anchor.clone(),
            token: token.clone(),
            token_atoms: Amount(7u64.into()),
            native_atoms: Amount(3u64.into()),
            observed_at_ms: 9_800,
            valid_until_ms: 10_950,
            market_feed: None,
        };
        let message = signing_message(&observation).unwrap();
        let mut book = PriceBook {
            schema_version: 1,
            prices: vec![SignedPrice {
                observation,
                signatures: keys
                    .iter()
                    .enumerate()
                    .map(|(i, k)| PriceSignature {
                        key_id: i.to_string(),
                        signature: hex::encode(k.sign(&message).as_ref()),
                    })
                    .collect(),
            }],
        };
        let policies = [policy];
        let fee = Amount(5_000u64.into());
        let price = QuotePrice::authorize(&book, &policies, anchor.clone(), &token, 10_100, 10_200)
            .unwrap();
        assert!(require_publication(&book, price.identity()).is_ok());
        assert_eq!(
            require_publication(&book, (price.identity().0, 6)).unwrap_err().0,
            "NATIVE_VALUATION_QUOTE_PRICE_CHANGED",
        );
        assert_eq!(
            require_publication(&book, ("other book", 5)).unwrap_err().0,
            "NATIVE_VALUATION_QUOTE_PRICE_CHANGED",
        );
        let mut valuation = price.fee_evidence(&fee).unwrap();
        assert_eq!(
            audit(&valuation, &fee, &token, &block, &genesis, 10_200).unwrap(),
            Amount(11_667u64.into())
        );
        assert!(audit(&valuation, &fee, &token, &block, &genesis, 10_950).is_err());
        let mut legacy = valuation.clone();
        legacy["publicationRevision"] = 0.into();
        legacy["ratios"].as_object_mut().unwrap().remove("publicationRevision");
        assert!(audit(&legacy, &fee, &token, &block, &genesis, 10_200).is_ok());
        legacy["ratios"]["publicationRevision"] = Value::Null;
        assert!(audit(&legacy, &fee, &token, &block, &genesis, 10_200).is_err());
        valuation["feeTokenAtoms"] = "11666".into();
        assert!(audit(&valuation, &fee, &token, &block, &genesis, 10_200).is_err());
        let mut other = anchor.clone();
        other.parent_hash = key(5);
        assert!(QuotePrice::authorize(&book, &policies, other, &token, 10_100, 10_200).is_err());
        assert!(
            QuotePrice::authorize(&book, &policies, anchor.clone(), &token, 10_100, 10_801)
                .is_err()
        );
        book.prices[0].signatures.pop();
        assert!(QuotePrice::authorize(&book, &policies, anchor, &token, 10_100, 10_200).is_err());
    }
}
