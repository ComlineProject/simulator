//! Read a raw tap [`Frame`] back into something the inspector can show — the same
//! envelope / handshake decoders the engine uses, plus a decode of the sub-frame
//! body with the connection's wire format. Ported from `framedecode.ts`.

use comline_runtime::contract::{name_hash, HandshakeFrame, Outcome, RequestCall, WireFormat};
use serde::Serialize;
use std::collections::HashMap;

use serde_json::Value;

use crate::format::Codec;
use crate::frame::Frame;
use crate::envelope::WireEnvelope;
use crate::packed::Body;
use crate::shape::{ErrorShape, FnShape, TypeDef};

/// Everything the inspector renders for one frame.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameDetail {
    /// `"handshake"` | `"request"` | `"response"` | `"unknown"`.
    pub kind: &'static str,
    /// The envelope name, or `"undecodable"` when the body would not parse.
    pub envelope: String,
    /// request: the function name (resolved from the call address).
    #[serde(rename = "fn", skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// request: the decoded params.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    /// response: the decoded ok body.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<Value>,
    /// response: a raised error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub err: Option<ErrDetail>,
    /// response: the provider faulted. No ordinal and no body to show.
    #[serde(skip_serializing_if = "core::ops::Not::not")]
    pub fault: bool,
    /// response: why the provider faulted, when the simulator knows. Not
    /// decoded from the bytes — a fault carries no reason on the wire — but
    /// read off the recorded frame.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// handshake: the fields it carries (names resolved where known).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handshake: Option<HandshakeDetail>,
    /// handshake under `comline.handshake@2`: the message, as the runtime decodes it
    /// (`{ "type": "hello" | "answer" | "verdict", "message": ... }`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handshake2: Option<Value>,
}

#[derive(Debug, Serialize)]
pub struct ErrDetail {
    pub ordinal: u16,
    pub body: Value,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HandshakeDetail {
    pub ir_hash: String,
    pub wire_format: String,
    pub envelope: String,
    pub caps: u32,
}

/// What the decoder needs from the connection to resolve a frame.
pub struct DecodeCtx<'a> {
    pub client_name: &'a str,
    pub server_name: &'a str,
    pub envelope: WireEnvelope,
    pub codec: Codec,
    /// Function names in protocol order — resolves a comline.call request's call id.
    pub fn_names: &'a [&'a str],
    /// The protocol's functions, in order — a request's arguments are laid out
    /// by them.
    pub functions: &'a [FnShape],
    /// Every type the project declares.
    pub types: &'a [TypeDef],
    /// The server's schema's errors — a raised error's body is laid out by the
    /// fields of the one its ordinal names.
    pub errors: &'a [ErrorShape],
    /// request id → index into `functions`, for a response's return type.
    pub fn_of: &'a HashMap<u64, usize>,
}

impl DecodeCtx<'_> {
    fn ok_body(&self, request_id: u64) -> Option<Body<'_>> {
        let f = self.functions.get(*self.fn_of.get(&request_id)?)?;
        Some(Body::Return(f.returns.as_ref()))
    }

    fn err_body(&self, ordinal: u16) -> Option<Body<'_>> {
        let e = self.errors.iter().find(|e| e.ordinal == ordinal)?;
        Some(Body::Fields(&e.fields))
    }
}

impl FrameDetail {
    fn bare(kind: &'static str, envelope: String) -> Self {
        Self {
            kind,
            envelope,
            function: None,
            request_id: None,
            params: None,
            ok: None,
            err: None,
            fault: false,
            note: None,
            handshake: None,
            handshake2: None,
        }
    }
}

/// FNV-1a hash → readable name, for the handshake's wire-format / envelope.
fn name_of(hash: u64) -> String {
    for name in [
        comline_runtime::contract::FORMAT_JSON,
        comline_runtime::contract::FORMAT_MSGPACK,
        comline_runtime::contract::FORMAT_PACKED,
        WireEnvelope::Call1.name(),
        WireEnvelope::Call2(0).name(),
        WireEnvelope::Call3(0).name(),
        WireEnvelope::Jsonrpc.name(),
    ] {
        if name_hash(name) == hash {
            return name.to_string();
        }
    }
    format!("{hash:#x}")
}

/// `(value, decoded_ok)`. An empty slice is `null`; a slice the codec will not
/// decode is a `"<N undecodable bytes>"` placeholder with `decoded_ok = false`.
///
/// A JSON-RPC frame carries its params / body as raw JSON regardless of the
/// wire format, so those are always JSON-decoded; a comline.call frame's body is
/// whatever the connection's codec produced, laid out as `body` when it's known
/// (`comline.packed@1` can't be read without it).
fn body_of(
    bytes: &[u8],
    codec: Codec,
    always_json: bool,
    body: Option<Body<'_>>,
    types: &[TypeDef],
) -> (Value, bool) {
    if bytes.is_empty() {
        return (Value::Null, true);
    }
    let decoded = if always_json {
        serde_json::from_slice::<Value>(bytes).ok()
    } else if let Some(body) = body {
        codec.decode_body(bytes, body, types).ok()
    } else {
        codec.decode::<Value>(bytes).ok()
    };
    match decoded {
        Some(v) => (v, true),
        None => (
            Value::String(format!("<{} undecodable bytes>", bytes.len())),
            false,
        ),
    }
}

/// Decode `frame` against `ctx`.
pub fn describe_frame(frame: &Frame, ctx: &DecodeCtx<'_>) -> FrameDetail {
    let bytes = &frame.bytes;

    // Handshake — unambiguous: fixed length + `CO` magic.
    if bytes.len() == 31 {
        if let Some(hs) = HandshakeFrame::decode(bytes) {
            let mut d = FrameDetail::bare("handshake", ctx.envelope.name().to_string());
            d.handshake = Some(HandshakeDetail {
                ir_hash: format!("{:#018x}", hs.ir_hash),
                wire_format: name_of(hs.wire_format),
                envelope: name_of(hs.envelope),
                caps: hs.capabilities,
            });
            return d;
        }
    }

    if bytes.starts_with(&[0x43, 0x4f, 2]) {
        if let Ok(message) = comline_runtime::handshake::v2::Message::decode(bytes) {
            let mut d = FrameDetail::bare("handshake", ctx.envelope.name().to_string());
            d.handshake2 = serde_json::to_value(&message).ok();
            return d;
        }
    }

    let envelope = ctx.envelope;
    let name = envelope.name().to_string();
    let jsonrpc = envelope.is_named();

    if frame.from == ctx.client_name {
        let Some(req) = envelope.decode_request(bytes) else {
            return FrameDetail::bare("unknown", name);
        };
        let shape = match req.call {
            RequestCall::Id(id) => ctx.functions.iter().find(|f| f.call_id() == id),
            RequestCall::Name(n) => ctx.functions.iter().find(|f| f.name == n),
        };
        let function = match req.call {
            RequestCall::Id(id) => shape
                .map(|f| f.name.clone())
                .unwrap_or_else(|| format!("#{id}")),
            RequestCall::Name(n) => n.to_string(),
        };
        let (params, ok) = body_of(
            req.params,
            ctx.codec,
            jsonrpc,
            shape.map(|f| Body::Args(&f.args)),
            ctx.types,
        );
        let mut d = FrameDetail::bare("request", if ok { name } else { "undecodable".into() });
        d.function = Some(function);
        d.request_id = Some(req.request_id.to_string());
        d.params = Some(params);
        return d;
    }

    let Some((request_id, outcome)) = envelope.decode_response(bytes) else {
        return FrameDetail::bare("unknown", name);
    };
    let mut d = FrameDetail::bare("response", name);
    d.request_id = Some(request_id.to_string());
    match outcome {
        Outcome::Ok(payload) => {
            let (value, ok) = body_of(
                payload,
                ctx.codec,
                jsonrpc,
                ctx.ok_body(request_id),
                ctx.types,
            );
            d.ok = Some(value);
            if !ok {
                d.envelope = "undecodable".into();
            }
        }
        Outcome::Err { id, body } => {
            let (value, ok) = body_of(body, ctx.codec, jsonrpc, ctx.err_body(id), ctx.types);
            d.err = Some(ErrDetail {
                ordinal: id,
                body: value,
            });
            if !ok {
                d.envelope = "undecodable".into();
            }
        }
        Outcome::Fault => {
            d.fault = true;
            d.note = frame.note.clone();
        }
    }
    d
}

/// `de ad be ef` — space-separated hex, for the raw-bytes view.
pub fn to_hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Engine;
    use crate::fixtures as chat;
    use serde_json::json;

    fn detail(engine: &Engine, conn: &str, seq: u32) -> FrameDetail {
        let info = engine.wire_info(conn).unwrap();
        let frame = engine
            .tap(conn)
            .unwrap()
            .frames
            .iter()
            .find(|f| f.seq == seq)
            .unwrap();
        describe_frame(
            frame,
            &DecodeCtx {
                client_name: info.client_name,
                server_name: info.server_name,
                envelope: info.envelope,
                codec: info.codec,
                fn_names: &info.fn_names,
                functions: info.functions,
                types: info.types,
                errors: info.errors,
                fn_of: info.fn_of,
            },
        )
    }

    /// [`chat::session`] with its connection speaking JSON.
    fn json_session() -> crate::model::Session {
        let mut session = chat::session();
        session.set_transport(chat::CONN, crate::model::EnvelopeChoice::Auto, Codec::Json);
        session
    }

    fn engine_on(session: &crate::model::Session) -> Engine {
        let mut e = Engine::new();
        e.sync(session);
        e
    }

    #[test]
    fn decodes_the_handshake_request_and_response_of_a_round_trip() {
        let mut e = engine_on(&json_session());
        e.call(chat::CONN, "send", &json!(["hi"])).unwrap();
        e.run();

        // frames: 1,2 handshake · 3 request · 4 response
        let hs = detail(&e, chat::CONN, 1);
        assert_eq!(hs.kind, "handshake");
        let h = hs.handshake.unwrap();
        assert_eq!(h.wire_format, comline_runtime::contract::FORMAT_JSON);
        assert_eq!(h.envelope, WireEnvelope::Call2(0).name());
        assert_eq!(h.ir_hash, "0x9f2b1c7d4e6a8035"); // the `chat` fixture's placeholder hash

        let req = detail(&e, chat::CONN, 3);
        assert_eq!(req.kind, "request");
        assert_eq!(req.function.as_deref(), Some("send"));
        assert_eq!(req.params, Some(json!(["hi"])));
        assert_eq!(req.request_id.as_deref(), Some("1"));

        let res = detail(&e, chat::CONN, 4);
        assert_eq!(res.kind, "response");
        assert_eq!(res.request_id.as_deref(), Some("1"));
        assert_eq!(res.ok, Some(json!({ "body": "HELLO", "seq": 1 })));
        assert!(res.err.is_none());
    }

    #[test]
    fn a_packed_request_and_response_decode_by_the_schema() {
        let mut e = chat::engine(); // a new connection speaks `comline.packed@1`
        e.call(chat::CONN, "send", &json!(["hi"])).unwrap();
        e.run();

        let h = detail(&e, chat::CONN, 1).handshake.unwrap();
        assert_eq!(h.wire_format, comline_runtime::contract::FORMAT_PACKED);

        let req = detail(&e, chat::CONN, 3);
        assert_eq!(req.kind, "request");
        assert_eq!(req.envelope, WireEnvelope::Call2(0).name());
        assert_eq!(req.function.as_deref(), Some("send"));
        assert_eq!(req.params, Some(json!({ "text": "hi" })));

        let res = detail(&e, chat::CONN, 4);
        assert_eq!(res.kind, "response");
        assert_eq!(res.envelope, WireEnvelope::Call2(0).name());
        assert_eq!(res.ok, Some(json!({ "body": "HELLO", "seq": 1 })));
    }

    #[test]
    fn a_corrupted_response_body_reads_as_undecodable() {
        // JSON: `comline.packed@1` has no tags, so a flipped bit there often still
        // decodes — to the wrong value.
        let mut session = json_session();
        session.connections[0].faults.corrupt_prob = 1.0;
        session.connections[0].faults.apply_to = crate::faults::FaultDir::Responses;
        session.call_timeout_ms = 0.0;
        let mut e = Engine::new();
        e.sync(&session);
        e.call(chat::CONN, "send", &json!(["hi"])).unwrap();
        e.run();

        let res = detail(&e, chat::CONN, 4);
        assert_eq!(res.kind, "response");
        assert_eq!(res.envelope, "undecodable");
    }

    #[test]
    fn a_fault_frame_is_a_response_with_no_ordinal_and_no_body() {
        let mut session = chat::session();
        session
            .set_behavior(
                &session
                    .instances
                    .iter()
                    .find(|i| i.role == crate::model::Role::Server)
                    .unwrap()
                    .id
                    .clone(),
                "send",
                crate::behavior::BehaviorKind::Fault,
                Some(json!({})),
            )
            .unwrap();
        let mut e = Engine::new();
        e.sync(&session);
        e.call(chat::CONN, "send", &json!(["hi"])).unwrap();
        e.run();

        let res = detail(&e, chat::CONN, 4);
        assert_eq!(res.kind, "response");
        assert!(res.fault, "the inspector shows it as a fault");
        assert!(res.err.is_none(), "a fault has no ordinal to show");
        assert!(res.ok.is_none());
        // and it is not reported as a broken frame
        assert_ne!(res.envelope, "undecodable");
    }

    #[test]
    fn a_fault_frame_shows_why_the_provider_faulted() {
        let mut session = chat::session();
        session
            .set_behavior(
                &session
                    .instances
                    .iter()
                    .find(|i| i.role == crate::model::Role::Server)
                    .unwrap()
                    .id
                    .clone(),
                "send",
                crate::behavior::BehaviorKind::Forward,
                Some(json!({ "viaConnectionId": "", "targetFn": "send" })),
            )
            .unwrap();
        let mut e = Engine::new();
        e.sync(&session);
        e.call(chat::CONN, "send", &json!(["hi"])).unwrap();
        e.run();

        let res = detail(&e, chat::CONN, 4);
        assert!(res.fault);
        assert_eq!(res.note.as_deref(), Some("forward: pick a connection"));
    }

    #[test]
    fn a_raised_error_decodes_its_ordinal_and_body() {
        // An undeclared error: only a self-describing format can carry it.
        let mut session = json_session();
        session
            .set_behavior(
                &session
                    .instances
                    .iter()
                    .find(|i| i.role == crate::model::Role::Server)
                    .unwrap()
                    .id
                    .clone(),
                "send",
                crate::behavior::BehaviorKind::Raise,
                Some(json!({ "ordinal": 4, "data": { "why": "no" } })),
            )
            .unwrap();
        let mut e = Engine::new();
        e.sync(&session);
        e.call(chat::CONN, "send", &json!(["hi"])).unwrap();
        e.run();

        let res = detail(&e, chat::CONN, 4);
        let err = res.err.unwrap();
        assert_eq!(err.ordinal, 4);
        assert_eq!(err.body, json!({ "why": "no" }));
    }

    #[test]
    fn to_hex_is_space_separated_lowercase() {
        assert_eq!(to_hex(&[0xde, 0xad, 0x00, 0x0f]), "de ad 00 0f");
    }
}
