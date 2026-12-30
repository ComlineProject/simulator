//! A [`Session`] ⇄ URL-safe string. `shape` is dropped (it's recomputed from the
//! open schemas); everything else — nodes, instances, behaviours, connections,
//! faults, seed, clock mode — is JSON wrapped in a `{ v, session }` envelope,
//! base64url-encoded. The string goes in the URL fragment (`#s=…`) so a topology
//! is shareable by link.
//!
//! Ported from the playground's `session-codec.ts`. Slightly stricter on a
//! malformed link (a wrong-typed scalar is rejected rather than coerced), but
//! the same in the cases that matter: a well-formed link round-trips, garbage
//! returns `None`.

use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::{alphabet, Engine};
use serde::{Deserialize, Serialize};

use crate::engine::decode_hello;
use crate::model::Session;
use crate::shape::{find_protocol, ProjectShape};

const VERSION: u32 = 1;

/// base64url, no padding on encode, indifferent to it on decode (matches the
/// TS `btoa`/`atob` pair with its manual `+/=` fixups).
const B64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::URL_SAFE,
    GeneralPurposeConfig::new()
        .with_encode_padding(false)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

#[derive(Serialize)]
struct EnvelopeRef<'a> {
    v: u32,
    session: &'a Session,
}

#[derive(Deserialize)]
struct EnvelopeOwned {
    v: u32,
    session: Session,
}

/// Encode `session` to the `#s=…` payload.
pub fn encode_session(session: &Session) -> String {
    let env = EnvelopeRef {
        v: VERSION,
        session,
    };
    let json = serde_json::to_vec(&env).expect("a session always serializes");
    B64.encode(json)
}

/// Decode a payload against the current `shape`. `None` if it isn't a session
/// string this build understands. Instances keep their stored `ir_hash`, so a
/// schema that has moved on since the link was made loads them *stale* — the
/// resync flow then applies.
///
/// A stored `Hello` can also be from before its format changed, and then no runtime
/// reads it. An instance whose schema is still the same takes the current one.
pub fn decode_session(encoded: &str, shape: ProjectShape) -> Option<Session> {
    let bytes = B64.decode(encoded.trim()).ok()?;
    let env: EnvelopeOwned = serde_json::from_slice(&bytes).ok()?;
    if env.v != VERSION {
        return None;
    }
    let mut session = env.session;
    session.shape = shape;
    session.reseed_counters();
    let outdated: Vec<String> = session
        .instances
        .iter()
        .filter(|i| {
            i.hello
                .as_deref()
                .is_some_and(|h| decode_hello(h).is_none())
        })
        .filter(|i| {
            find_protocol(&session.shape, &i.schema_ns, &i.protocol)
                .is_some_and(|(schema, _)| schema.ir_hash == i.ir_hash)
        })
        .map(|i| i.id.clone())
        .collect();
    for id in outdated {
        session.resync_instance(&id);
    }
    Some(session)
}

/// Read the `s=` value from a URL fragment / query string (`#s=…` or `&s=…`),
/// if present. The payload is pure base64url so `decodeURIComponent` is a
/// no-op, but a `%XX`-escaped fragment is still unescaped for safety.
pub fn session_from_hash(hash: &str) -> Option<String> {
    let start = ["#s=", "&s=", "?s="]
        .iter()
        .find_map(|p| hash.find(p).map(|i| i + p.len()))
        .or_else(|| hash.strip_prefix("s=").map(|_| 2))?;
    let rest = &hash[start..];
    let value = &rest[..rest.find('&').unwrap_or(rest.len())];
    Some(percent_decode(value))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::behavior::BehaviorKind;
    use crate::fixtures::shape as chat_shape;
    use crate::model::{InstanceSpec, Placement, Role};

    fn peopled_session() -> Session {
        let mut s = Session::empty(chat_shape());
        let srv = s.add_instance(
            InstanceSpec {
                schema_ns: "chat".into(),
                protocol: "Chat".into(),
                role: Role::Server,
            },
            Placement::default(),
        );
        let cli = s.add_instance(
            InstanceSpec {
                schema_ns: "chat".into(),
                protocol: "Chat".into(),
                role: Role::Client,
            },
            Placement::default(),
        );
        let c = s.add_connection(&cli, &srv).unwrap();
        s.set_behavior(&srv, "send", BehaviorKind::Echo, None)
            .unwrap();
        s.connections
            .iter_mut()
            .find(|x| x.id == c)
            .unwrap()
            .faults
            .drop_prob = 0.5;
        s.latency_ms = 25.0;
        s.seed = 99;
        s
    }

    #[test]
    fn round_trips_a_populated_session() {
        let original = peopled_session();
        let encoded = encode_session(&original);
        assert!(
            !encoded.contains(['+', '/', '=']),
            "payload is base64url, unpadded"
        );

        let back = decode_session(&encoded, chat_shape()).expect("decodes");
        assert_eq!(back.instances, original.instances);
        assert_eq!(back.connections, original.connections);
        assert_eq!(back.nodes, original.nodes);
        assert_eq!((back.latency_ms, back.seed), (25.0, 99));
        // the shape is re-injected, never carried in the link
        assert_eq!(back.shape, chat_shape());
    }

    /// One package's `Hello`, from before and after each number in it got an identity.
    const OLD_HELLO: &str = "434f020100706c617967726f756e6400000000000000010000030052185fd60992ad43029cc29962b3afb4014e6ede7cc8f5aa52ce169f9e656740e20258809aaf4b47d56c69b2c1fc9d4330c10100000100be5c782fc7798dcfa1ebcc312dc947a90100";
    const HELLO: &str = "434f020100706c617967726f756e6400000000000000010000030052185fd60992ad43029cc29962b3afb4014e6ede7cc8f5aa52ce169f9e656740e20258809aaf4b47d56c69b2c1fc9d4330c10100494d4bec000100be5c782fc7798dcfa1ebcc312dc947a90100892e3b6800";

    /// The `chat` shape on `comline.handshake@2`, its ends sending `hello`.
    fn handshake2_shape(hello: &str) -> ProjectShape {
        let mut shape = chat_shape();
        shape.connection = Some(crate::shape::ConnectionShape {
            envelope: "comline.call@3".into(),
            handshake: "comline.handshake@2".into(),
            params: Default::default(),
            hello: Some(hello.into()),
        });
        shape
    }

    /// The `Hello`s a link's instances have once it's opened: a link made with
    /// `stored` on an earlier schema where `edited`, opened where `HELLO` is current.
    fn reopened(stored: &str, edited: bool) -> Vec<Option<String>> {
        let mut session = peopled_session();
        for i in &mut session.instances {
            i.hello = Some(stored.into());
            if edited {
                i.ir_hash = "0xbefore".into();
            }
        }
        decode_session(&encode_session(&session), handshake2_shape(HELLO))
            .unwrap()
            .instances
            .into_iter()
            .map(|i| i.hello)
            .collect()
    }

    #[test]
    fn a_hello_from_before_its_format_changed_is_replaced() {
        assert!(decode_hello(OLD_HELLO).is_none());
        assert!(decode_hello(HELLO).is_some());
        assert_eq!(reopened(OLD_HELLO, false), vec![Some(HELLO.to_string()); 2]);
    }

    #[test]
    fn an_end_on_an_earlier_schema_stays_stale() {
        // Its own `Hello` can't be read, but the current one isn't its either.
        assert_eq!(
            reopened(OLD_HELLO, true),
            vec![Some(OLD_HELLO.to_string()); 2]
        );
        // One that can be read is kept, whatever the schema.
        let other = HELLO.replace("be5c782f", "00000000");
        assert_eq!(reopened(&other, false), vec![Some(other.clone()); 2]);
        assert_eq!(reopened(&other, true), vec![Some(other.clone()); 2]);
    }

    #[test]
    fn a_decoded_session_keeps_adding_ids_without_collision() {
        let encoded = encode_session(&peopled_session());
        let mut back = decode_session(&encoded, chat_shape()).unwrap();
        // peopled_session used i1, i2 — the next must be i3
        let next = back.add_instance(
            InstanceSpec {
                schema_ns: "chat".into(),
                protocol: "Chat".into(),
                role: Role::Client,
            },
            Placement::default(),
        );
        assert_eq!(next, "i3");
    }

    #[test]
    fn rejects_garbage_wrong_version_and_non_base64() {
        assert!(decode_session("not base64!!!", chat_shape()).is_none());
        assert!(decode_session("", chat_shape()).is_none());
        assert!(decode_session(&B64.encode(b"{\"not\":\"a session\"}"), chat_shape()).is_none());

        let wrong_v =
            B64.encode(br#"{"v":2,"session":{"nodes":[],"instances":[],"connections":[]}}"#);
        assert!(decode_session(&wrong_v, chat_shape()).is_none());
    }

    #[test]
    fn decodes_a_minimal_session_with_scalar_defaults() {
        let minimal =
            B64.encode(br#"{"v":1,"session":{"nodes":[],"instances":[],"connections":[]}}"#);
        let s = decode_session(&minimal, chat_shape()).expect("minimal link decodes");
        assert_eq!(s.latency_ms, 0.0);
        assert_eq!(s.call_timeout_ms, 3000.0);
        assert_eq!(s.seed, 1);
        assert_eq!(s.clock_mode, crate::model::ClockMode::Real);
    }

    #[test]
    fn session_from_hash_finds_the_payload() {
        assert_eq!(session_from_hash("#s=abc123"), Some("abc123".to_string()));
        assert_eq!(
            session_from_hash("#foo=1&s=payload_-9&t=2"),
            Some("payload_-9".to_string())
        );
        assert_eq!(session_from_hash("s=bare"), Some("bare".to_string()));
        assert_eq!(session_from_hash("#no-session-here"), None);
        assert_eq!(session_from_hash(""), None);
    }

    #[test]
    fn session_from_hash_unescapes_percent_encoding() {
        // `-` is %2D; a fragment that got fully URL-encoded still resolves
        assert_eq!(session_from_hash("#s=ab%2Dcd"), Some("ab-cd".to_string()));
    }

    #[test]
    fn hash_payload_round_trips_end_to_end() {
        let encoded = encode_session(&peopled_session());
        let url_fragment = format!("#s={encoded}&other=stuff");
        let extracted = session_from_hash(&url_fragment).unwrap();
        assert_eq!(extracted, encoded);
        assert!(decode_session(&extracted, chat_shape()).is_some());
    }
}
