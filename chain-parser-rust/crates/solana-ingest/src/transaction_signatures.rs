use solana_message::{v1, VersionedMessage};
use solana_signature::Signature;

pub(crate) enum SignatureError {
    Message,
    Signature,
}

pub(crate) fn verify(
    message: &VersionedMessage,
    mut signatures: impl Iterator<Item = Option<Signature>>,
) -> Result<(), SignatureError> {
    let header = message.header();
    let required = usize::from(header.num_required_signatures);
    let keys = message.static_account_keys();
    if usize::from(header.num_readonly_signed_accounts) >= required
        || required + usize::from(header.num_readonly_unsigned_accounts) > keys.len()
    {
        return Err(SignatureError::Message);
    }
    if let VersionedMessage::V1(v1_message) = message {
        // The v1 encoder writes several vector lengths with integer casts.
        // Check their native limits before producing any signed bytes.
        v1_message.validate().map_err(|_| SignatureError::Message)?;
        if 1 + v1_message.size() + required * 64 > v1::MAX_TRANSACTION_SIZE {
            return Err(SignatureError::Message);
        }
    }
    let bytes = wincode::serialize(message).map_err(|_| SignatureError::Message)?;
    for key in &keys[..required] {
        let signature = signatures.next().flatten().ok_or(SignatureError::Message)?;
        if !signature.verify(key.as_ref(), &bytes) {
            return Err(SignatureError::Signature);
        }
    }
    if signatures.next().is_some() {
        return Err(SignatureError::Message);
    }
    Ok(())
}
