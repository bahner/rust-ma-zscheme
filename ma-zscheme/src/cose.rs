//! COSE object signing and verification.
//!
//! `(sign value)` and `(verify signed)` are portable statements: the host keys
//! them, and the payload records which entity the host attests as issuer. The
//! platform supplies the signing key and, for a remote signer, a DID document
//! resolver; these helpers do the COSE work.

use ma_core::{Did, DidDocumentResolver, SigningKey};

use crate::cbor::value_to_cbor;
use crate::host::VerifiedCose;
use crate::SchemeVal;

/// Sign a Scheme value as `issuer`.
///
/// [`SchemeVal::Bytes`] is signed as-is; every other value is CBOR-encoded
/// first. The returned bytes are a tagged `COSE_Sign1` object.
///
/// # Errors
///
/// Returns `Err` if the value cannot be CBOR-encoded, the issuer does not
/// share the signing key's base DID, or the signature cannot be produced.
pub fn sign_value(
    signing_key: &SigningKey,
    issuer: &str,
    value: &SchemeVal,
) -> Result<Vec<u8>, String> {
    let data = match value {
        SchemeVal::Bytes(bytes) => bytes.clone(),
        other => {
            let mut out = Vec::new();
            ciborium::ser::into_writer(&value_to_cbor(other), &mut out)
                .map_err(|error| format!("sign: CBOR encode: {error}"))?;
            out
        }
    };
    ma_core::cose::sign_as(signing_key, issuer, &data).map_err(|error| format!("sign: {error}"))
}

/// Verify a tagged or untagged `COSE_Sign1` object and return its issuer and
/// inner data.
///
/// When `local` names this host's signing key and DID, a signer with the same
/// base DID is verified against that key directly. Any other signer is
/// resolved through `resolver` and verified against its DID document, which is
/// validated and proof-verified in the process.
///
/// # Errors
///
/// Returns `Err` if the object cannot be decoded or verified, the signer
/// cannot be resolved, or the issuer is not bound to the signing DID.
pub async fn verify_value(
    signed: &[u8],
    local: Option<(&SigningKey, &str)>,
    resolver: &dyn DidDocumentResolver,
) -> Result<VerifiedCose, String> {
    let kid = ma_core::cose::peek_signer(signed).map_err(|error| format!("verify: {error}"))?;
    let base_id = Did::try_from(kid.as_str())
        .map_err(|error| format!("verify: {error}"))?
        .base_id();

    let local_matches = match local {
        Some((_, local_did)) => {
            Did::try_from(local_did)
                .map_err(|error| format!("verify: {error}"))?
                .base_id()
                == base_id
        }
        None => false,
    };

    let verified = if let (Some((signing_key, _)), true) = (local, local_matches) {
        ma_core::cose::verify_with_key(signed, &signing_key.verifying_key())
            .map_err(|error| format!("verify: {error}"))?
    } else {
        let document = resolver
            .resolve(&base_id)
            .await
            .map_err(|error| format!("verify: {error}"))?;
        ma_core::cose::verify_with_document(signed, &document)
            .map_err(|error| format!("verify: {error}"))?
    };

    Ok(VerifiedCose {
        issuer: verified.issuer,
        data: verified.data,
    })
}

#[cfg(test)]
mod tests {
    use super::{sign_value, verify_value};
    use crate::cbor::value_from_cbor;
    use crate::SchemeVal;
    use ma_core::{
        Did, DidDocumentResolver, Document, EncryptionKey, SigningKey, VerificationMethod,
    };
    use std::collections::BTreeMap;

    /// Deterministic local identity: the DID and signing key both derive from
    /// `secret`, and the document is built and signed the same way ma-core's
    /// own identity bootstrap does it.
    fn local_identity(secret: [u8; 32]) -> (SigningKey, Document) {
        let ipns = ma_core::ipns_from_secret(secret).expect("ipns");
        let base = Did::new_identity(ipns).expect("base did");
        let signing_key = SigningKey::from_private_key_bytes(
            base.with_fragment("sign").expect("sign did"),
            secret,
        )
        .expect("signing key");

        let mut document = Document::new(&base, &base);
        let sign_vm = VerificationMethod::new(
            base.base_id(),
            base.base_id(),
            signing_key.key_type.clone(),
            "sign",
            signing_key.public_key_multibase.clone(),
        )
        .expect("sign vm");
        let encryption_key =
            EncryptionKey::generate(base.with_fragment("enc").expect("enc did")).expect("enc key");
        let enc_vm = VerificationMethod::new(
            base.base_id(),
            base.base_id(),
            encryption_key.key_type.clone(),
            "enc",
            encryption_key.public_key_multibase.clone(),
        )
        .expect("enc vm");

        document
            .add_verification_method(sign_vm.clone())
            .expect("add sign vm");
        document
            .add_verification_method(enc_vm.clone())
            .expect("add enc vm");
        document.assertion_method = vec![sign_vm.id.clone()];
        document.key_agreement = vec![enc_vm.id.clone()];
        document
            .sign(&signing_key, &sign_vm)
            .expect("sign document");

        (signing_key, document)
    }

    /// Resolver stub: answers only for documents it was given.
    #[derive(Default)]
    struct StubResolver {
        documents: Vec<Document>,
    }

    #[async_trait::async_trait]
    impl DidDocumentResolver for StubResolver {
        async fn resolve(&self, did: &str) -> ma_core::Result<Document> {
            self.documents
                .iter()
                .find(|document| document.id == did)
                .cloned()
                .ok_or_else(|| ma_core::Error::Resolution {
                    did: did.to_string(),
                    detail: "not found".to_string(),
                })
        }
    }

    fn decode_data(data: &[u8]) -> SchemeVal {
        let value: ciborium::Value = ciborium::de::from_reader(data).expect("decode data");
        value_from_cbor(&value)
    }

    #[test]
    fn sign_and_verify_locally() {
        let (key, document) = local_identity([7u8; 32]);
        let issuer = format!("{}#alice", document.id);

        let signed = sign_value(&key, &issuer, &SchemeVal::Str("hello".to_string())).expect("sign");
        let verified = futures::executor::block_on(verify_value(
            &signed,
            Some((&key, document.id.as_str())),
            &StubResolver::default(),
        ))
        .expect("verify");

        assert_eq!(verified.issuer, issuer);
        assert!(
            matches!(decode_data(&verified.data), SchemeVal::Str(s) if s == "hello"),
            "data should decode back to the signed string"
        );
    }

    #[test]
    fn sign_bytes_is_signed_as_is() {
        let (key, document) = local_identity([7u8; 32]);
        let payload = vec![0x00, 0x01, 0xfe, 0xff];

        let signed =
            sign_value(&key, &document.id, &SchemeVal::Bytes(payload.clone())).expect("sign bytes");
        let verified = futures::executor::block_on(verify_value(
            &signed,
            Some((&key, document.id.as_str())),
            &StubResolver::default(),
        ))
        .expect("verify");

        assert_eq!(verified.data, payload, "bytes must not be CBOR-wrapped");
    }

    #[test]
    fn sign_and_verify_a_map() {
        let (key, document) = local_identity([7u8; 32]);
        let mut map = BTreeMap::new();
        map.insert("name".to_string(), SchemeVal::Str("lamp".to_string()));
        map.insert("count".to_string(), SchemeVal::Int(3));
        map.insert(
            "flags".to_string(),
            SchemeVal::List(vec![SchemeVal::Bool(true)]),
        );

        let signed = sign_value(&key, &document.id, &SchemeVal::Map(map)).expect("sign map");
        let verified = futures::executor::block_on(verify_value(
            &signed,
            Some((&key, document.id.as_str())),
            &StubResolver::default(),
        ))
        .expect("verify");

        let SchemeVal::Map(decoded) = decode_data(&verified.data) else {
            panic!("expected a map");
        };
        assert!(matches!(
            decoded.get("name"),
            Some(SchemeVal::Str(name)) if name == "lamp"
        ));
        assert!(matches!(decoded.get("count"), Some(SchemeVal::Int(3))));
        let Some(SchemeVal::List(flags)) = decoded.get("flags") else {
            panic!("expected flags list");
        };
        assert!(matches!(flags[0], SchemeVal::Bool(true)));
    }

    #[test]
    fn sign_and_verify_a_list() {
        let (key, document) = local_identity([7u8; 32]);
        let value = SchemeVal::List(vec![
            SchemeVal::Str("a".to_string()),
            SchemeVal::Float(1.5),
            SchemeVal::Nil,
        ]);

        let signed = sign_value(&key, &document.id, &value).expect("sign list");
        let verified = futures::executor::block_on(verify_value(
            &signed,
            Some((&key, document.id.as_str())),
            &StubResolver::default(),
        ))
        .expect("verify");

        let SchemeVal::List(decoded) = decode_data(&verified.data) else {
            panic!("expected a list");
        };
        assert!(matches!(&decoded[0], SchemeVal::Str(s) if s == "a"));
        assert!(matches!(&decoded[1], SchemeVal::Float(f) if (*f - 1.5).abs() < f64::EPSILON));
        assert!(matches!(&decoded[2], SchemeVal::Nil));
    }

    #[test]
    fn sign_rejects_a_foreign_issuer() {
        let (key, _document) = local_identity([7u8; 32]);
        let other = ma_core::ipns_from_secret([9u8; 32]).expect("ipns");
        let issuer = format!("did:ma:{other}#alice");

        let error = sign_value(&key, &issuer, &SchemeVal::Nil).expect_err("foreign issuer");
        assert!(error.starts_with("sign:"), "unexpected error: {error}");
    }

    #[test]
    fn verify_rejects_a_tampered_object() {
        let (key, document) = local_identity([7u8; 32]);
        let mut signed =
            sign_value(&key, &document.id, &SchemeVal::Str("hello".to_string())).expect("sign");
        if let Some(last) = signed.last_mut() {
            *last ^= 0x01;
        }

        let error = futures::executor::block_on(verify_value(
            &signed,
            Some((&key, document.id.as_str())),
            &StubResolver::default(),
        ))
        .expect_err("tampered object");
        assert!(error.starts_with("verify:"), "unexpected error: {error}");
    }

    #[test]
    fn verify_rejects_a_different_key() {
        let (owner, document) = local_identity([7u8; 32]);
        // Same DID and fragment, different key material.
        let ipns = ma_core::ipns_from_secret([7u8; 32]).expect("ipns");
        let other_key = SigningKey::from_private_key_bytes(
            Did::new_url(ipns, Some("sign")).expect("did url"),
            [9u8; 32],
        )
        .expect("other key");

        let signed =
            sign_value(&owner, &document.id, &SchemeVal::Str("hello".to_string())).expect("sign");
        futures::executor::block_on(verify_value(
            &signed,
            Some((&other_key, document.id.as_str())),
            &StubResolver::default(),
        ))
        .expect_err("wrong key");
    }

    #[test]
    fn verify_resolves_a_remote_document() {
        let (key, document) = local_identity([7u8; 32]);
        let issuer = format!("{}#bob", document.id);
        let signed =
            sign_value(&key, &issuer, &SchemeVal::Str("remote".to_string())).expect("sign");

        let resolver = StubResolver {
            documents: vec![document.clone()],
        };
        let verified = futures::executor::block_on(verify_value(&signed, None, &resolver))
            .expect("remote verify");

        assert_eq!(verified.issuer, issuer);
        assert!(matches!(decode_data(&verified.data), SchemeVal::Str(s) if s == "remote"));
    }

    #[test]
    fn verify_rejects_the_wrong_remote_document() {
        let (key, document) = local_identity([7u8; 32]);
        let (_other_key, other_document) = local_identity([9u8; 32]);
        let signed = sign_value(&key, &document.id, &SchemeVal::Nil).expect("sign");

        let resolver = StubResolver {
            documents: vec![other_document],
        };
        futures::executor::block_on(verify_value(&signed, None, &resolver))
            .expect_err("wrong document");
    }

    #[test]
    fn nested_attestation_preserves_both_layers() {
        let (key, document) = local_identity([7u8; 32]);
        let issuer = format!("{}#alice", document.id);

        let inner =
            sign_value(&key, &issuer, &SchemeVal::Str("inner".to_string())).expect("inner sign");
        let outer =
            sign_value(&key, &issuer, &SchemeVal::Bytes(inner.clone())).expect("outer sign");

        let verified_outer = futures::executor::block_on(verify_value(
            &outer,
            Some((&key, document.id.as_str())),
            &StubResolver::default(),
        ))
        .expect("outer verify");
        assert_eq!(
            verified_outer.data, inner,
            "the inner object must be preserved byte-for-byte"
        );

        let verified_inner = futures::executor::block_on(verify_value(
            &verified_outer.data,
            Some((&key, document.id.as_str())),
            &StubResolver::default(),
        ))
        .expect("inner verify");
        assert_eq!(verified_inner.issuer, issuer);
        assert_eq!(verified_outer.issuer, verified_inner.issuer);
        assert!(matches!(decode_data(&verified_inner.data), SchemeVal::Str(s) if s == "inner"));
    }
}
