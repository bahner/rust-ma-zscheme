//! CBOR ↔ `SchemeVal` conversion and actor reply decoding.
//!
//! These helpers are shared by every host: the native CLI and the browser
//! operator both encode Scheme values as CBOR for actor traffic and decode
//! actor replies back into [`SchemeVal`]s. Keeping them here means one wire
//! representation, not one per host.

use crate::SchemeVal;

/// Encode a [`SchemeVal`] as a [`ciborium::Value`].
///
/// Lambdas and builtins cannot be represented as data, so they are encoded as
/// their display string.
#[must_use]
pub fn value_to_cbor(value: &SchemeVal) -> ciborium::Value {
    use ciborium::Value as V;
    match value {
        SchemeVal::Str(s) => V::Text(s.clone()),
        SchemeVal::Bytes(bytes) => V::Bytes(bytes.clone()),
        SchemeVal::Int(n) => V::Integer(ciborium::value::Integer::from(*n)),
        SchemeVal::Float(f) => V::Float(*f),
        SchemeVal::Bool(b) => V::Bool(*b),
        SchemeVal::Nil => V::Null,
        SchemeVal::List(items) => V::Array(items.iter().map(value_to_cbor).collect()),
        SchemeVal::Map(map) => V::Map(
            map.iter()
                .map(|(key, value)| (V::Text(key.clone()), value_to_cbor(value)))
                .collect(),
        ),
        // Lambdas and builtins can't be serialised — use their display string.
        other => V::Text(other.display()),
    }
}

/// Decode a [`ciborium::Value`] into a [`SchemeVal`].
///
/// A CBOR map whose keys are not all text cannot become a
/// [`SchemeVal::Map`] (which is string-keyed), so it decodes to a
/// [`SchemeVal::List`] of `(key value)` pairs instead.
#[must_use]
pub fn value_from_cbor(value: &ciborium::Value) -> SchemeVal {
    use ciborium::Value as V;
    match value {
        V::Text(s) => SchemeVal::Str(s.clone()),
        V::Bytes(bytes) => SchemeVal::Bytes(bytes.clone()),
        V::Integer(n) => {
            let value = i128::from(*n);
            i64::try_from(value).map_or_else(|_| SchemeVal::Str(value.to_string()), SchemeVal::Int)
        }
        V::Float(f) => SchemeVal::Float(*f),
        V::Bool(b) => SchemeVal::Bool(*b),
        V::Null => SchemeVal::Nil,
        V::Array(items) => SchemeVal::List(items.iter().map(value_from_cbor).collect()),
        V::Map(pairs) => {
            let mut map = std::collections::BTreeMap::new();
            for (key, value) in pairs {
                let V::Text(key) = key else {
                    return SchemeVal::List(
                        pairs
                            .iter()
                            .map(|(key, value)| {
                                SchemeVal::List(vec![value_from_cbor(key), value_from_cbor(value)])
                            })
                            .collect(),
                    );
                };
                map.insert(key.clone(), value_from_cbor(value));
            }
            SchemeVal::Map(map)
        }
        V::Tag(_, inner) => value_from_cbor(inner),
        _ => SchemeVal::Str(format!("{value:?}")),
    }
}

/// Decode an actor reply payload into a [`SchemeVal`].
///
/// A bare `:ok` atom and its array forms (`[:ok]`, `[:ok, payload]`) are
/// understood as success acks; `[:error, reason]` becomes `Err(reason)`.
/// Payloads that are not CBOR at all are returned as lossy UTF-8 text.
///
/// # Errors
///
/// Returns `Err(reason)` when the payload is an `[:error, reason]` reply.
pub fn decode_reply(payload: &[u8]) -> Result<SchemeVal, String> {
    use ciborium::Value as V;
    let val: V = match ciborium::de::from_reader(payload) {
        Ok(v) => v,
        Err(_) => return Ok(SchemeVal::Str(String::from_utf8_lossy(payload).to_string())),
    };
    match &val {
        // A bare :ok ack is an atom, not nothing — preserve it so callers
        // can see the success ack (display "ok", equality with ":ok") instead
        // of conflating it with Nil/().
        V::Text(s) if s == ":ok" => Ok(SchemeVal::Str(s.clone())),
        V::Array(items) => match (items.first(), items.get(1)) {
            (Some(V::Text(verb)), _) if verb == ":ok" => match items.get(1) {
                Some(v) => Ok(value_from_cbor(v)),
                // [:ok] with no payload is the array form of the bare ack.
                None => Ok(SchemeVal::Str(":ok".to_string())),
            },
            (Some(V::Text(verb)), _) if verb == ":error" => {
                let reason = items
                    .get(1)
                    .and_then(|v| {
                        if let V::Text(s) = v {
                            Some(s.clone())
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| String::from_utf8_lossy(payload).to_string());
                Err(reason)
            }
            _ => Ok(value_from_cbor(&val)),
        },
        _ => Ok(value_from_cbor(&val)),
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_reply, value_from_cbor, value_to_cbor};
    use crate::SchemeVal;
    use ciborium::Value as V;
    use std::collections::BTreeMap;

    fn cbor_bytes(value: &V) -> Vec<u8> {
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(value, &mut bytes).unwrap();
        bytes
    }

    fn string(value: SchemeVal) -> String {
        match value {
            SchemeVal::Str(s) => s,
            other => panic!("expected string, got {other:?}"),
        }
    }

    #[test]
    fn bytes_round_trip_through_cbor_value() {
        let value = SchemeVal::Bytes(vec![0x89, b'P', b'N', b'G']);
        let SchemeVal::Bytes(bytes) = value_from_cbor(&value_to_cbor(&value)) else {
            panic!("expected byte value");
        };
        assert_eq!(bytes, vec![0x89, b'P', b'N', b'G']);
    }

    #[test]
    fn strings_round_trip_through_cbor_value() {
        let value = SchemeVal::Str("hello, sailor".to_string());
        assert_eq!(
            string(value_from_cbor(&value_to_cbor(&value))),
            "hello, sailor"
        );
    }

    #[test]
    fn integers_round_trip_including_the_extremes() {
        for n in [0, 42, -1, i64::MIN, i64::MAX] {
            let SchemeVal::Int(decoded) = value_from_cbor(&value_to_cbor(&SchemeVal::Int(n)))
            else {
                panic!("expected integer for {n}");
            };
            assert_eq!(decoded, n);
        }
    }

    #[test]
    fn floats_round_trip_through_cbor_value() {
        for f in [0.0, -0.25, 1.5, 1.0e100] {
            let SchemeVal::Float(decoded) = value_from_cbor(&value_to_cbor(&SchemeVal::Float(f)))
            else {
                panic!("expected float for {f}");
            };
            assert!((decoded - f).abs() < f64::EPSILON * f.abs().max(1.0));
        }
    }

    #[test]
    fn booleans_and_nil_round_trip_through_cbor_value() {
        assert!(matches!(
            value_from_cbor(&value_to_cbor(&SchemeVal::Bool(true))),
            SchemeVal::Bool(true)
        ));
        assert!(matches!(
            value_from_cbor(&value_to_cbor(&SchemeVal::Bool(false))),
            SchemeVal::Bool(false)
        ));
        assert!(matches!(
            value_from_cbor(&value_to_cbor(&SchemeVal::Nil)),
            SchemeVal::Nil
        ));
    }

    #[test]
    fn empty_collections_round_trip_through_cbor_value() {
        let SchemeVal::List(items) = value_from_cbor(&value_to_cbor(&SchemeVal::List(vec![])))
        else {
            panic!("expected list");
        };
        assert!(items.is_empty());

        let SchemeVal::Map(map) = value_from_cbor(&value_to_cbor(&SchemeVal::Map(BTreeMap::new())))
        else {
            panic!("expected map");
        };
        assert!(map.is_empty());
    }

    #[test]
    fn nested_lists_round_trip_through_cbor_value() {
        let value = SchemeVal::List(vec![
            SchemeVal::Int(1),
            SchemeVal::List(vec![
                SchemeVal::Str("two".to_string()),
                SchemeVal::Bool(true),
            ]),
        ]);
        let SchemeVal::List(items) = value_from_cbor(&value_to_cbor(&value)) else {
            panic!("expected list");
        };
        assert!(matches!(items[0], SchemeVal::Int(1)));
        let SchemeVal::List(inner) = &items[1] else {
            panic!("expected nested list");
        };
        assert_eq!(string(inner[0].clone()), "two");
        assert!(matches!(inner[1], SchemeVal::Bool(true)));
    }

    #[test]
    fn nested_maps_round_trip_through_cbor_value() {
        let mut inner = BTreeMap::new();
        inner.insert("b".to_string(), SchemeVal::Int(2));
        let mut outer = BTreeMap::new();
        outer.insert("a".to_string(), SchemeVal::Map(inner));
        outer.insert("c".to_string(), SchemeVal::List(vec![SchemeVal::Nil]));

        let SchemeVal::Map(map) = value_from_cbor(&value_to_cbor(&SchemeVal::Map(outer))) else {
            panic!("expected map");
        };
        let Some(SchemeVal::Map(inner)) = map.get("a") else {
            panic!("expected nested map");
        };
        assert!(matches!(inner.get("b"), Some(SchemeVal::Int(2))));
        let Some(SchemeVal::List(items)) = map.get("c") else {
            panic!("expected nested list");
        };
        assert!(matches!(items[0], SchemeVal::Nil));
    }

    #[test]
    fn map_with_a_non_text_key_decodes_as_key_value_pairs() {
        let value = V::Map(vec![
            (V::Integer(1.into()), V::Text("one".to_string())),
            (V::Text("two".to_string()), V::Text("deux".to_string())),
        ]);

        let SchemeVal::List(entries) = value_from_cbor(&value) else {
            panic!("expected a list of key/value pairs");
        };
        assert_eq!(entries.len(), 2);
        let SchemeVal::List(first) = &entries[0] else {
            panic!("expected a pair");
        };
        assert!(matches!(first[0], SchemeVal::Int(1)));
        assert_eq!(string(first[1].clone()), "one");
        let SchemeVal::List(second) = &entries[1] else {
            panic!("expected a pair");
        };
        assert_eq!(string(second[0].clone()), "two");
        assert_eq!(string(second[1].clone()), "deux");
    }

    #[test]
    fn bare_ok_ack_is_preserved_as_an_atom_not_nil() {
        assert_eq!(
            string(
                decode_reply(&cbor_bytes(&V::Text(":ok".to_string()))).expect("decode :ok atom")
            ),
            ":ok"
        );
    }

    #[test]
    fn empty_ok_array_is_the_array_form_of_the_bare_ack() {
        assert_eq!(
            string(
                decode_reply(&cbor_bytes(&V::Array(vec![V::Text(":ok".to_string())])))
                    .expect("decode [:ok]")
            ),
            ":ok"
        );
    }

    #[test]
    fn ok_array_with_text_payload_returns_the_payload() {
        assert_eq!(
            string(
                decode_reply(&cbor_bytes(&V::Array(vec![
                    V::Text(":ok".to_string()),
                    V::Text("prop updated".to_string()),
                ])))
                .expect("decode [:ok, text]")
            ),
            "prop updated"
        );
    }

    #[test]
    fn ok_array_with_integer_payload_returns_the_integer() {
        assert!(matches!(
            decode_reply(&cbor_bytes(&V::Array(vec![
                V::Text(":ok".to_string()),
                V::Integer(42.into()),
            ])))
            .expect("decode [:ok, 42]"),
            SchemeVal::Int(42)
        ));
    }

    #[test]
    fn error_array_returns_the_reason() {
        assert_eq!(
            decode_reply(&cbor_bytes(&V::Array(vec![
                V::Text(":error".to_string()),
                V::Text("not authorised to edit props".to_string()),
            ])))
            .expect_err("expected error reply"),
            "not authorised to edit props"
        );
    }

    #[test]
    fn error_array_without_reason_falls_back_to_the_lossy_payload() {
        let reason = decode_reply(&cbor_bytes(&V::Array(vec![V::Text(":error".to_string())])))
            .expect_err("expected error reply");
        assert!(
            reason.contains(":error"),
            "fallback reason should contain the verb: {reason:?}"
        );
    }

    #[test]
    fn non_cbor_payload_decodes_as_lossy_text() {
        let reason = string(decode_reply(b"\xff\xff\xff").expect("lossy decode"));
        assert_eq!(reason, "\u{fffd}".repeat(3));
    }

    #[test]
    fn plain_cbor_text_returns_the_text() {
        assert_eq!(
            string(decode_reply(&cbor_bytes(&V::Text("plain".to_string()))).expect("decode text")),
            "plain"
        );
    }
}
