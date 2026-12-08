//! Actor term encoding.
//!
//! An actor message body is a CBOR term: a bare `:verb` text atom when the
//! call has no arguments, otherwise the array `[:verb, arg, …]`. These
//! helpers build that term so every host speaks the same wire form.

use crate::cbor::value_to_cbor;
use crate::SchemeVal;

/// Ensure an actor string has a leading `@` or `did:` prefix.
///
/// An already-qualified actor (`@alias` or a bare `did:` DID) is returned
/// unchanged; anything else is treated as an alias name and prefixed with `@`.
#[must_use]
pub fn normalize_actor(input: &str) -> String {
    if input.starts_with('@') || input.starts_with("did:") {
        input.to_string()
    } else {
        format!("@{input}")
    }
}

/// Encode an actor call as a CBOR term.
///
/// `verb` gains a leading `:` when it has none. With no arguments the term is
/// a bare text atom, otherwise it is the array `[:verb, arg, …]`.
///
/// # Errors
///
/// Returns `Err` if the term cannot be serialised to CBOR.
pub fn encode_actor(verb: &str, args: &[SchemeVal]) -> Result<Vec<u8>, String> {
    let atom = if verb.starts_with(':') {
        verb.to_string()
    } else {
        format!(":{verb}")
    };
    let value = if args.is_empty() {
        ciborium::Value::Text(atom)
    } else {
        let mut items = Vec::with_capacity(1 + args.len());
        items.push(ciborium::Value::Text(atom));
        items.extend(args.iter().map(value_to_cbor));
        ciborium::Value::Array(items)
    };
    let mut body = Vec::new();
    ciborium::ser::into_writer(&value, &mut body).map_err(|error| error.to_string())?;
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::{encode_actor, normalize_actor};
    use crate::cbor::value_from_cbor;
    use crate::SchemeVal;
    use ciborium::Value as V;
    use std::collections::BTreeMap;

    fn decode(body: &[u8]) -> V {
        ciborium::de::from_reader(body).expect("decode term")
    }

    #[test]
    fn normalize_actor_adds_the_at_sign() {
        assert_eq!(normalize_actor("alice"), "@alice");
    }

    #[test]
    fn normalize_actor_leaves_explicit_actors_unchanged() {
        assert_eq!(normalize_actor("@alice"), "@alice");
        assert_eq!(normalize_actor("did:ma:x#room"), "did:ma:x#room");
    }

    #[test]
    fn encode_actor_without_args_is_a_bare_text_atom() {
        let body = encode_actor("look", &[]).expect("encode :look");
        assert!(matches!(decode(&body), V::Text(atom) if atom == ":look"));
    }

    #[test]
    fn encode_actor_adds_the_leading_colon() {
        let body = encode_actor("look", &[]).expect("encode look");
        assert!(matches!(decode(&body), V::Text(atom) if atom == ":look"));
    }

    #[test]
    fn encode_actor_keeps_an_empty_colon_verb_as_an_atom() {
        let body = encode_actor(":", &[]).expect("encode :");
        assert!(matches!(decode(&body), V::Text(atom) if atom == ":"));
    }

    #[test]
    fn encode_actor_with_args_is_an_array() {
        let body = encode_actor("say", &[SchemeVal::Str("hello".to_string())]).expect("encode");
        let V::Array(items) = decode(&body) else {
            panic!("expected an array term");
        };
        assert!(matches!(&items[0], V::Text(atom) if atom == ":say"));
        assert!(matches!(&items[1], V::Text(text) if text == "hello"));
    }

    #[test]
    fn encode_actor_preserves_structured_args() {
        let mut map = BTreeMap::new();
        map.insert("name".to_string(), SchemeVal::Str("lamp".to_string()));
        map.insert("count".to_string(), SchemeVal::Int(2));
        let args = vec![
            SchemeVal::Bytes(vec![0x00, 0x01, 0xff]),
            SchemeVal::List(vec![SchemeVal::Str("a".to_string()), SchemeVal::Bool(true)]),
            SchemeVal::Map(map),
        ];

        let body = encode_actor("configure", &args).expect("encode");
        let V::Array(items) = decode(&body) else {
            panic!("expected an array term");
        };
        assert_eq!(items.len(), 4, "verb plus three arguments");

        assert!(matches!(&items[1], V::Bytes(bytes) if bytes == &[0x00, 0x01, 0xff]));
        let SchemeVal::List(list) = value_from_cbor(&items[2]) else {
            panic!("expected a list argument");
        };
        assert!(matches!(&list[0], SchemeVal::Str(s) if s == "a"));
        assert!(matches!(&list[1], SchemeVal::Bool(true)));
        let SchemeVal::Map(decoded) = value_from_cbor(&items[3]) else {
            panic!("expected a map argument");
        };
        assert!(matches!(
            decoded.get("name"),
            Some(SchemeVal::Str(name)) if name == "lamp"
        ));
        assert!(matches!(decoded.get("count"), Some(SchemeVal::Int(2))));
    }
}
