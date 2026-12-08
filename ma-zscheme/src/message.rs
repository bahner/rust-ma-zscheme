//! ma message construction.
//!
//! Hosts build actor and text messages with these helpers so the transport
//! envelope (message type, content type, signature) is identical wherever the
//! message originates.

use crate::term::encode_actor;
use crate::SchemeVal;

/// Build a signed actor message addressed to a DID-URL.
///
/// The body is the actor term produced by [`encode_actor`]; the message is
/// signed with `signing_key`.
///
/// # Errors
///
/// Returns `Err` if `target` is not a valid DID-URL, the term cannot be
/// encoded, or the message cannot be signed.
pub fn build_actor_message(
    sender: &str,
    signing_key: &ma_core::SigningKey,
    target: &str,
    verb: &str,
    args: &[SchemeVal],
) -> Result<ma_core::Message, String> {
    ma_core::Did::validate_url(target).map_err(|error| error.to_string())?;
    let body = encode_actor(verb, args)?;
    ma_core::Message::new(
        sender,
        target,
        ma_core::MESSAGE_TYPE_MESSAGE,
        ma_core::CONTENT_TYPE_TERM,
        &body,
        signing_key,
    )
    .map_err(|error| error.to_string())
}

/// Build a signed plain-text message addressed to a DID-URL.
///
/// # Errors
///
/// Returns `Err` if `target` is not a valid DID-URL or the message cannot be
/// signed.
pub fn build_text_message(
    sender: &str,
    signing_key: &ma_core::SigningKey,
    target: &str,
    body: &str,
) -> Result<ma_core::Message, String> {
    ma_core::Did::validate_url(target).map_err(|error| error.to_string())?;
    ma_core::Message::new(
        sender,
        target,
        ma_core::MESSAGE_TYPE_MESSAGE,
        "text/plain",
        body.as_bytes(),
        signing_key,
    )
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{build_actor_message, build_text_message};
    use crate::cbor::value_from_cbor;
    use crate::SchemeVal;
    use ciborium::Value as V;
    use ma_core::{Did, SigningKey};

    const IPNS: &str = "k51qzi5uqu5dj9807pbuod1pplf0vxh8m4lfy3ewl9qbm2s8dsf9ugdf9gedhr";

    fn signing_key(fragment: &str, seed: u8) -> SigningKey {
        let did = Did::new_url(IPNS, Some(fragment)).expect("did url");
        SigningKey::from_private_key_bytes(did, [seed; 32]).expect("signing key")
    }

    fn target() -> String {
        format!("did:ma:{IPNS}#room")
    }

    #[test]
    fn build_actor_message_addresses_the_target() {
        let key = signing_key("sign", 7);
        let sender = format!("did:ma:{IPNS}#alice");
        let target = target();

        let message = build_actor_message(&sender, &key, &target, ":look", &[]).expect("message");
        assert_eq!(message.from, sender);
        assert_eq!(message.to, target);
    }

    #[test]
    fn build_actor_message_uses_the_term_content_type() {
        let key = signing_key("sign", 7);
        let message = build_actor_message(&format!("did:ma:{IPNS}"), &key, &target(), ":look", &[])
            .expect("message");
        assert_eq!(message.content_type, ma_core::CONTENT_TYPE_TERM);
    }

    #[test]
    fn build_actor_message_body_decodes_to_the_expected_term() {
        let key = signing_key("sign", 7);
        let args = [SchemeVal::Str("north".to_string()), SchemeVal::Int(2)];
        let message = build_actor_message(&format!("did:ma:{IPNS}"), &key, &target(), "go", &args)
            .expect("message");

        let term: V = ciborium::de::from_reader(message.payload().as_slice()).expect("term");
        let V::Array(items) = term else {
            panic!("expected an array term");
        };
        assert!(matches!(&items[0], V::Text(verb) if verb == ":go"));
        assert!(matches!(&items[1], V::Text(word) if word == "north"));
        assert!(matches!(value_from_cbor(&items[2]), SchemeVal::Int(2)));
    }

    #[test]
    fn build_actor_message_rejects_an_invalid_target() {
        let key = signing_key("sign", 7);
        let error = build_actor_message("did:ma:alice", &key, "not a did", ":look", &[])
            .expect_err("invalid target");
        assert!(error.contains("DID"), "unexpected error: {error}");
    }

    #[test]
    fn build_text_message_uses_plain_text() {
        let key = signing_key("sign", 7);
        let sender = format!("did:ma:{IPNS}#alice");
        let message = build_text_message(&sender, &key, &target(), "hello there").expect("message");

        assert_eq!(message.content_type, "text/plain");
        assert_eq!(message.payload(), b"hello there");
        assert_eq!(message.from, sender);
        assert_eq!(message.to, target());
    }
}
