//! The envelopes a connection can speak, all of them `comline-runtime`'s:
//! `Call1Envelope`, `Call2Envelope`, `Call3Envelope` and
//! `JsonRpcEnvelope`. The simulator
//! frames and parses through them, so its frames are the runtime's, byte for
//! byte.
//!
//! [`WireEnvelope`] is the enum the engine holds. It is *not* an impl of the
//! runtime's `Envelope` trait: a name-oriented envelope needs the function name,
//! and that comes from a runtime-parsed `ProtocolShape` (not a `&'static str`
//! the way `contract::Call` wants it). So requests go out through the
//! envelopes' `encode_request_body`, which takes `(call_id, name)` and a body
//! the codec has already laid out.
//!
//! **Request ids are the simulator's own**, not a runtime `State`'s: it plays
//! both ends of every connection on one simulated clock, so the engine hands
//! out ids itself and tracks what's in flight, timed out or answered. The
//! envelopes only write the id they're given.

use comline_runtime::contract::{
    Call1Envelope, Call2Envelope, Call3Envelope, ConnectionEnvelope, Envelope, Frame, Outcome,
    ProtocolNumber, Request,
};
use comline_runtime::envelope::JsonRpcEnvelope;

/// How a connection frames its calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireEnvelope {
    /// `comline.call@1`: a request names its call but not its protocol.
    Call1,
    /// `comline.call@2`: every frame carries its kind and the protocol's number
    /// on the connection.
    Call2(ProtocolNumber),
    /// `comline.call@3`, the default: `comline.call@2` with a request addressed by
    /// wire numbers, the protocol's and the function's, as varints. Replies
    /// are `comline.call@2`'s.
    Call3(ProtocolNumber),
    /// JSON-RPC 2.0, as a lockstep `Client` speaks it: the simulator's
    /// JSON-RPC protocols are all provided by the server, and the Rust
    /// generator puts such a package on a `Client`, not a `Connection`. So
    /// a one-way call still carries its `id` (`Client::notify`); only on a
    /// `Connection` would it be a notification without one.
    Jsonrpc,
}

impl WireEnvelope {
    pub fn name(self) -> &'static str {
        match self {
            WireEnvelope::Call1 => comline_runtime::contract::ENVELOPE_CALL1,
            WireEnvelope::Call2(_) => comline_runtime::contract::ENVELOPE_CALL2,
            WireEnvelope::Call3(_) => comline_runtime::contract::ENVELOPE_CALL3,
            WireEnvelope::Jsonrpc => comline_runtime::contract::ENVELOPE_JSONRPC,
        }
    }

    /// `true` if this envelope carries the call by name (JSON-RPC) rather than by
    /// the append-only ordinal.
    pub fn is_named(self) -> bool {
        matches!(self, WireEnvelope::Jsonrpc)
    }

    /// Frame a request around `body`, the params already encoded by the
    /// connection's codec. `call_name` is for JSON-RPC; the comline.call envelopes
    /// ignore it. `one_way` is for an envelope that can put it on the wire:
    /// `comline.call@2` can't, and the simulator's JSON-RPC is a `Client`'s (see
    /// [`WireEnvelope::Jsonrpc`]), so today no frame depends on it.
    pub fn encode_request(
        self,
        call_id: u16,
        call_name: &str,
        request_id: u64,
        one_way: bool,
        body: &[u8],
        out: &mut Vec<u8>,
    ) {
        match self {
            WireEnvelope::Call1 => {
                Call1Envelope.encode_request_body(call_id, call_name, request_id, body, out)
            }
            WireEnvelope::Call2(protocol) => ConnectionEnvelope::encode_request_body(
                &Call2Envelope,
                protocol,
                call_id,
                call_name,
                request_id,
                one_way,
                body,
                out,
            ),
            WireEnvelope::Call3(protocol) => ConnectionEnvelope::encode_request_body(
                &Call3Envelope,
                protocol,
                call_id,
                call_name,
                request_id,
                one_way,
                body,
                out,
            ),
            WireEnvelope::Jsonrpc => Envelope::encode_request_body(
                &JsonRpcEnvelope,
                call_id,
                call_name,
                request_id,
                body,
                out,
            ),
        }
    }

    pub fn decode_request<'f>(self, frame: &'f [u8]) -> Option<Request<'f>> {
        match self {
            WireEnvelope::Call1 => Call1Envelope.decode_request(frame),
            WireEnvelope::Call2(_) => match Call2Envelope.decode(frame)? {
                Frame::Request { request, .. } => Some(request),
                Frame::Reply { .. } => None,
            },
            WireEnvelope::Call3(_) => match Call3Envelope.decode(frame)? {
                Frame::Request { request, .. } => Some(request),
                Frame::Reply { .. } => None,
            },
            WireEnvelope::Jsonrpc => Envelope::decode_request(&JsonRpcEnvelope, frame),
        }
    }

    pub fn encode_response_ok(self, request_id: u64, payload: &[u8], out: &mut Vec<u8>) {
        match self {
            WireEnvelope::Call1 => Call1Envelope.encode_response_ok(request_id, payload, out),
            WireEnvelope::Call2(protocol) | WireEnvelope::Call3(protocol) => {
                Call2Envelope.encode_reply(protocol, request_id, &Outcome::Ok(payload), out)
            }
            WireEnvelope::Jsonrpc => JsonRpcEnvelope.encode_response_ok(request_id, payload, out),
        }
    }

    pub fn encode_response_err(self, request_id: u64, id: u16, body: &[u8], out: &mut Vec<u8>) {
        match self {
            WireEnvelope::Call1 => Call1Envelope.encode_response_err(request_id, id, body, out),
            WireEnvelope::Call2(protocol) | WireEnvelope::Call3(protocol) => Call2Envelope
                .encode_reply(protocol, request_id, &Outcome::Err { id, body }, out),
            WireEnvelope::Jsonrpc => JsonRpcEnvelope.encode_response_err(request_id, id, body, out),
        }
    }

    /// Frame a provider fault — a failure the schema declares no error for.
    /// Each envelope renders it in its own idiom: the comline.call envelope has a
    /// third tag, JSON-RPC uses its reserved `-32603 Internal error`.
    pub fn encode_response_fault(self, request_id: u64, out: &mut Vec<u8>) {
        match self {
            WireEnvelope::Call1 => Call1Envelope.encode_response_fault(request_id, out),
            WireEnvelope::Call2(protocol) | WireEnvelope::Call3(protocol) => {
                Call2Envelope.encode_reply(protocol, request_id, &Outcome::Fault, out)
            }
            WireEnvelope::Jsonrpc => JsonRpcEnvelope.encode_response_fault(request_id, out),
        }
    }

    pub fn decode_response<'f>(self, frame: &'f [u8]) -> Option<(u64, Outcome<'f>)> {
        match self {
            WireEnvelope::Call1 => Call1Envelope.decode_response(frame),
            WireEnvelope::Call2(_) | WireEnvelope::Call3(_) => {
                match Call2Envelope.decode(frame)? {
                    Frame::Reply {
                        request_id,
                        outcome,
                        ..
                    } => Some((request_id, outcome)),
                    Frame::Request { .. } => None,
                }
            }
            WireEnvelope::Jsonrpc => JsonRpcEnvelope.decode_response(frame),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use comline_runtime::contract::RequestCall;

    /// Params as the JSON codec lays them out.
    fn json<P: serde::Serialize + ?Sized>(params: &P) -> Vec<u8> {
        serde_json::to_vec(params).unwrap()
    }

    #[test]
    fn jsonrpc_request_round_trips() {
        let f = WireEnvelope::Jsonrpc;
        let mut frame = Vec::new();
        f.encode_request(0, "greet", 1, false, &json(&(7u32, "x")), &mut frame);
        assert_eq!(
            std::str::from_utf8(&frame).unwrap(),
            r#"{"jsonrpc":"2.0","method":"greet","params":[7,"x"],"id":1}"#
        );

        let req = f.decode_request(&frame).unwrap();
        assert_eq!(req.call, RequestCall::Name("greet".into()));
        assert_eq!(req.request_id, 1);
        assert_eq!(req.params, br#"[7,"x"]"#);
    }

    #[test]
    fn jsonrpc_ok_and_err_responses_round_trip() {
        let f = WireEnvelope::Jsonrpc;

        let mut ok = Vec::new();
        f.encode_response_ok(9, br#"{"body":"hi"}"#, &mut ok);
        assert_eq!(
            f.decode_response(&ok),
            Some((9, Outcome::Ok(br#"{"body":"hi"}"#)))
        );

        let mut err = Vec::new();
        f.encode_response_err(9, 3, br#"{"why":"no"}"#, &mut err);
        assert_eq!(
            f.decode_response(&err),
            Some((
                9,
                Outcome::Err {
                    id: 3,
                    body: br#"{"why":"no"}"#
                }
            ))
        );
    }

    #[test]
    fn a_fault_round_trips_over_both_envelopes() {
        for f in [
            WireEnvelope::Call1,
            WireEnvelope::Call2(3),
            WireEnvelope::Jsonrpc,
        ] {
            let mut frame = Vec::new();
            f.encode_response_fault(9, &mut frame);
            assert_eq!(
                f.decode_response(&frame),
                Some((9, Outcome::Fault)),
                "{f:?}"
            );
        }
    }

    #[test]
    fn jsonrpc_renders_a_fault_as_its_own_internal_error() {
        let mut frame = Vec::new();
        WireEnvelope::Jsonrpc.encode_response_fault(4, &mut frame);
        assert_eq!(
            std::str::from_utf8(&frame).unwrap(),
            r#"{"jsonrpc":"2.0","error":{"code":-32603,"message":"Internal error"},"id":4}"#
        );
    }

    #[test]
    fn a_reserved_jsonrpc_code_is_not_mistaken_for_an_ordinal() {
        // -32601 is "method not found", not error ordinal 33039 (`-32601 as u16`).
        let frame = br#"{"jsonrpc":"2.0","error":{"code":-32601,"message":"nope"},"id":1}"#;
        assert_eq!(
            WireEnvelope::Jsonrpc.decode_response(frame),
            Some((1, Outcome::Fault))
        );
    }

    #[test]
    fn call1_still_works_through_the_enum() {
        let f = WireEnvelope::Call1;
        let mut frame = Vec::new();
        f.encode_request(2, "ignored", 5, false, &json(&("hi",)), &mut frame);
        let req = f.decode_request(&frame).unwrap();
        assert_eq!(req.call, RequestCall::Id(2));
        assert_eq!(req.request_id, 5);

        let mut resp = Vec::new();
        f.encode_response_ok(5, b"body", &mut resp);
        assert_eq!(f.decode_response(&resp), Some((5, Outcome::Ok(b"body"))));
    }

    #[test]
    fn the_two_request_frames_differ_as_their_specs_say() {
        let mut dg = Vec::new();
        WireEnvelope::Call1.encode_request(0, "send", 1, false, &json(&("hi",)), &mut dg);
        let mut rpc = Vec::new();
        WireEnvelope::Jsonrpc.encode_request(0, "send", 1, false, &json(&("hi",)), &mut rpc);

        // comline.call@1: [call_id u16 LE][request_id u64 LE][json params]
        assert_eq!(&dg[..2], &[0, 0]);
        assert!(dg.ends_with(br#"["hi"]"#));
        // json-rpc: a self-describing text frame
        assert!(std::str::from_utf8(&rpc)
            .unwrap()
            .contains(r#""method":"send""#));
    }

    #[test]
    fn call2_frames_carry_their_kind_and_protocol() {
        let f = WireEnvelope::Call2(3);
        let mut req = Vec::new();
        f.encode_request(2, "ignored", 5, false, &json(&("hi",)), &mut req);
        // [kind 0][protocol varint][call_id u16 LE][request_id u64 LE][params]
        assert_eq!(&req[..4], &[0, 3, 2, 0]);
        let decoded = f.decode_request(&req).unwrap();
        assert_eq!(decoded.call, RequestCall::Id(2));
        assert_eq!(decoded.request_id, 5);
        // A request is never mistaken for a reply, which comline.call@1 can't tell.
        assert_eq!(f.decode_response(&req), None);

        let mut resp = Vec::new();
        f.encode_response_ok(5, b"body", &mut resp);
        assert_eq!(&resp[..2], &[1, 3]);
        assert_eq!(f.decode_response(&resp), Some((5, Outcome::Ok(b"body"))));
        assert_eq!(f.decode_request(&resp), None);

        let mut err = Vec::new();
        f.encode_response_err(5, 1, b"why", &mut err);
        assert_eq!(
            f.decode_response(&err),
            Some((
                5,
                Outcome::Err {
                    id: 1,
                    body: b"why"
                }
            ))
        );
    }

    // The cases below are runtime#45's `envelope-jsonrpc/found-*` conformance
    // vectors (runtime#41, #42), byte for byte.

    #[test]
    fn a_method_name_reads_in_any_json_spelling() {
        for (frame, name) in [
            // found-request-method-escaped-slash
            (
                &br#"{"jsonrpc":"2.0","method":"app.Chat\/count","params":[],"id":1}"#[..],
                "app.Chat/count",
            ),
            // found-request-method-unicode-escapes
            (
                br#"{"jsonrpc":"2.0","method":"\u0067reet\u00E9\ud83d\ude00","params":[],"id":1}"#,
                "greet\u{e9}\u{1f600}",
            ),
        ] {
            let req = WireEnvelope::Jsonrpc
                .decode_request(frame)
                .unwrap_or_else(|| panic!("refused {name:?}"));
            let RequestCall::Name(read) = req.call else {
                panic!("{:?}", req.call)
            };
            assert!(read == name, "{name:?}");
            assert_eq!(read.to_string(), name);
            assert_eq!(req.request_id, 1);
            assert_eq!(req.params, b"[]");
        }
    }

    #[test]
    fn a_method_name_is_written_as_serde_json_writes_it() {
        // found-request-method-needs-escapes
        let name = "app.Chat/say \"hi\" \\ \n\t\u{1}\u{1f}\u{7f} \u{e9}\u{1f600}";
        let mut frame = Vec::new();
        WireEnvelope::Jsonrpc.encode_request(0, name, 6, false, &json(&("hi",)), &mut frame);
        let expected = format!(
            r#"{{"jsonrpc":"2.0","method":{},"params":["hi"],"id":6}}"#,
            serde_json::to_string(name).unwrap()
        );
        assert_eq!(std::str::from_utf8(&frame).unwrap(), expected);
        let value: serde_json::Value = serde_json::from_slice(&frame).unwrap();
        assert_eq!(value["method"], name);

        let req = WireEnvelope::Jsonrpc.decode_request(&frame).unwrap();
        let RequestCall::Name(read) = req.call else {
            panic!("{:?}", req.call)
        };
        assert!(read == name);
    }

    #[test]
    fn invalid_utf8_anywhere_refuses_the_frame() {
        let requests: [&[u8]; 2] = [
            // found-reject-request-invalid-utf8-in-jsonrpc
            b"{\"jsonrpc\":\"2.\xff\",\"method\":\"greet\",\"params\":[],\"id\":1}",
            // found-reject-request-invalid-utf8-in-unknown-member
            b"{\"jsonrpc\":\"2.0\",\"method\":\"greet\",\"params\":[],\"x\":\"\xff\",\"id\":1}",
        ];
        for frame in requests {
            assert_eq!(
                WireEnvelope::Jsonrpc.decode_request(frame),
                None,
                "{}",
                String::from_utf8_lossy(frame)
            );
        }
        let responses: [&[u8]; 3] = [
            // found-reject-response-invalid-utf8-in-jsonrpc
            b"{\"jsonrpc\":\"2.\xff\",\"result\":1,\"id\":1}",
            // found-reject-response-invalid-utf8-in-unknown-member
            b"{\"jsonrpc\":\"2.0\",\"result\":1,\"x\":\"\xff\",\"id\":1}",
            // found-reject-response-invalid-utf8-in-error-message
            b"{\"jsonrpc\":\"2.0\",\"error\":{\"code\":1,\"message\":\"\xff\"},\"id\":1}",
        ];
        for frame in responses {
            assert_eq!(
                WireEnvelope::Jsonrpc.decode_response(frame),
                None,
                "{}",
                String::from_utf8_lossy(frame)
            );
        }
    }

    #[test]
    fn a_method_that_is_not_a_json_string_is_refused() {
        for frame in [
            &br#"{"jsonrpc":"2.0","method":7,"params":[],"id":1}"#[..],
            br#"{"jsonrpc":"2.0","method":"\ud800","params":[],"id":1}"#,
        ] {
            assert_eq!(WireEnvelope::Jsonrpc.decode_request(frame), None);
        }
    }

    #[test]
    fn a_one_way_call_is_framed_as_a_client_frames_it() {
        // No envelope the simulator speaks puts one-way on the wire:
        // comline.call@1 and @2 have no bit for it, and its JSON-RPC is a
        // lockstep `Client`'s, whose `notify` keeps the `id`.
        let body = json(&("hi",));
        for f in [
            WireEnvelope::Call1,
            WireEnvelope::Call2(3),
            WireEnvelope::Jsonrpc,
        ] {
            let (mut call, mut note) = (Vec::new(), Vec::new());
            f.encode_request(0, "note", 7, false, &body, &mut call);
            f.encode_request(0, "note", 7, true, &body, &mut note);
            assert_eq!(note, call, "{f:?}");
            assert_eq!(f.decode_request(&note).unwrap().request_id, 7, "{f:?}");
        }
        let mut note = Vec::new();
        WireEnvelope::Jsonrpc.encode_request(0, "note", 7, true, &body, &mut note);
        assert_eq!(
            std::str::from_utf8(&note).unwrap(),
            r#"{"jsonrpc":"2.0","method":"note","params":["hi"],"id":7}"#
        );
    }
}
