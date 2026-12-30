//! Signature of the format record.

use crate::{
    crypto::hybrid::{canonical_cbor, verify_hybrid_signature, HybridSigningKeyPair},
    error::{Result, SpaceError},
    model::{HybridSignature, HybridSigningPublicKey, SpaceFormat, SpaceId},
};
use serde::Serialize;

/// Record tag of the root signature over a [`SpaceFormat`].
const FORMAT_RECORD_TAG: &str = "space-format";

/// Everything in a [`SpaceFormat`] except its signature.
#[derive(Serialize)]
struct SpaceFormatBody<'a> {
    space_id: &'a SpaceId,
    format: u32,
}

fn payload(space_id: &SpaceId, format: u32) -> Result<Vec<u8>> {
    canonical_cbor(&SpaceFormatBody { space_id, format })
}

/// Sign with the root key that hosts may store data of `format` in its Space.
pub fn sign_space_format(root_signer: &HybridSigningKeyPair, format: u32) -> Result<SpaceFormat> {
    let space_id = root_signer.space_id();
    let signature: HybridSignature =
        root_signer.sign_record(FORMAT_RECORD_TAG, &payload(&space_id, format)?)?;
    let record = SpaceFormat {
        space_id,
        format,
        signature,
    };
    record.validate()?;
    Ok(record)
}

/// Verify number, Space and root signature of a format record.
pub(crate) fn verify_space_format(
    record: &SpaceFormat,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
) -> Result<()> {
    record.validate()?;
    if record.space_id != *expected_space_id || root_public_key.space_id()? != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "format record belongs to another Space".into(),
        });
    }
    let payload = payload(&record.space_id, record.format)?;
    verify_hybrid_signature(
        root_public_key,
        FORMAT_RECORD_TAG,
        &payload,
        &record.signature,
    )
}
