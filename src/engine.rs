//! The engine: many connections over one shared discrete-event [`Clock`], each a
//! tapped [`Channel`] + a [`GenericDispatch`] + its behaviour map. Ported from
//! `engine.ts`'s `Wires` / `connect`, minus the `async` `Client` / `Server` — a
//! call schedules a request-delivery event and settles later via [`Engine::result`].
//!
//! Cross-connection `forward` relays through a continuation map keyed by the
//! inner call's request id, with a `forwarding` set as the cycle guard — the
//! same shape as `Wires.forwardVia`, without parking a stack frame.
//!
//! A call with no reply inside its connection's timeout window settles as
//! [`CallResult::Timeout`] and the wire goes [`dead`](Engine::connection_dead)
//! (2c) — reopen it with [`Engine::rebuild`].
//!
//! [`Clock`]: crate::clock::Clock

use std::collections::{BTreeMap, HashMap, HashSet};

use comline_runtime::handshake::v2::{Exchange, Hello, Message, Negotiated, Params, Refusal, V2};
use comline_runtime::contract::{
    HandshakeCause, HandshakeFrame, Outcome, RuntimeError, Side, TransportOp, WireFormat,
};
use serde_json::{json, Value};

use crate::behavior::{BehaviorKind, BehaviorStep, SimOutcome};
use crate::clock::Clock;
use crate::faults::{Direction, FaultSpec};
use crate::format::Codec;
use crate::frame::Tap;
use crate::envelope::WireEnvelope;
use crate::generic::{BehaviorMap, GenericDispatch};
use crate::model::{Connection, EnvelopeChoice, Instance, Session};
use crate::packed::Body;
use crate::rng::Mulberry32;
use crate::shape::{
    find_protocol, protocol_number, ErrorShape, FnShape, Envelope as ShapeEnvelope, ProtocolShape,
    SchemaShape, TypeDef,
};
use crate::wire::{Channel, SendOutcome, REORDER_FLUSH_MS};

/// What a settled call produced.
#[derive(Debug, Clone, PartialEq)]
pub enum CallResult {
    /// A decoded success value.
    Ok(Value),
    /// A raised schema error: its schema-global `ordinal` and decoded `body`.
    Err { ordinal: u16, body: Value },
    /// The provider failed and the schema declares no error for it. There is no
    /// ordinal and no body — a fault is opaque by design.
    Fault,
    /// The response frame arrived but its body would not decode — e.g. a
    /// corrupted wire. The call never gets a clean value.
    Undecodable(String),
    /// No reply within the connection's call-timeout window. The wire is left
    /// `dead` — see [`Engine::connection_dead`].
    Timeout,
}

/// A scheduled step of the simulation, tagged with the connection it belongs to.
enum Event {
    DeliverToServer {
        conn: String,
        frame: Vec<u8>,
    },
    DeliverToClient {
        conn: String,
        frame: Vec<u8>,
    },
    FlushReorder {
        conn: String,
        dir: Direction,
    },
    CompleteReply {
        conn: String,
        request_id: u64,
        outcome: SimOutcome,
    },
    /// A call's timeout window elapsed. If it hasn't settled, it times out and
    /// its wire goes `dead`.
    Timeout {
        conn: String,
        request_id: u64,
    },
}

fn deliver_event(conn: String, dir: Direction, frame: Vec<u8>) -> Event {
    match dir {
        Direction::Request => Event::DeliverToServer { conn, frame },
        Direction::Response => Event::DeliverToClient { conn, frame },
    }
}

/// One live connection.
struct Wire {
    channel: Channel,
    dispatch: GenericDispatch,
    behaviors: BehaviorMap,
    client_id: String,
    server_id: String,
    client_name: String,
    server_name: String,
    envelope: WireEnvelope,
    codec: Codec,
    /// Every type the project declares, from every schema — `comline.packed@1` lays a
    /// body out by them.
    types: Vec<TypeDef>,
    /// The server's schema's errors — a raised error's body is laid out by the
    /// fields of the one its ordinal names.
    errors: Vec<ErrorShape>,
    /// request id → the called function's index in the protocol, so a response
    /// (which names no function) can be laid out by its return type. Kept for
    /// the wire's life: the inspector decodes old frames with it.
    fn_of: HashMap<u64, usize>,
    /// `None` when connected; otherwise why it was refused (`"handshake"` for a
    /// version / envelope / wire-format mismatch).
    error: Option<String>,
    /// How long a call on this wire waits for its reply before timing out.
    /// `0` = wait forever.
    timeout_ms: f64,
    /// Set once a call has timed out — the client half is desynced, every later
    /// call fails fast until the connection is reopened.
    dead: bool,
    /// Under `comline.handshake@2`: what the client end agreed, which says which calls
    /// it may send (`degrade` fails a call the server lacks locally).
    negotiated: Option<Negotiated>,
    /// The number the protocol's frames carry on this connection.
    protocol_number: u16,
}

impl Wire {
    /// The function `request_id` called, if this wire issued it.
    fn function_of(&self, request_id: u64) -> Option<&FnShape> {
        let index = *self.fn_of.get(&request_id)?;
        self.dispatch.protocol().functions.get(index)
    }

    fn error_of(&self, ordinal: u16) -> Option<&ErrorShape> {
        self.errors.iter().find(|e| e.ordinal == ordinal)
    }

    /// Encode a reply's ok value, laid out by the called function's return
    /// type. A call the wire doesn't know falls back to the untyped encode.
    fn encode_ok(
        &self,
        request_id: u64,
        value: &Value,
        out: &mut Vec<u8>,
    ) -> Result<(), RuntimeError> {
        match self.function_of(request_id) {
            Some(f) => {
                self.codec
                    .encode_body(value, Body::Return(f.returns.as_ref()), &self.types, out)
            }
            None => self.codec.encode(value, out),
        }
    }

    /// Encode a raised error's data, laid out by its fields.
    fn encode_err(
        &self,
        ordinal: u16,
        data: &Value,
        out: &mut Vec<u8>,
    ) -> Result<(), RuntimeError> {
        match self.error_of(ordinal) {
            Some(e) => self
                .codec
                .encode_body(data, Body::Fields(&e.fields), &self.types, out),
            None => self.codec.encode(data, out),
        }
    }

    fn decode_ok(&self, request_id: u64, bytes: &[u8]) -> Result<Value, RuntimeError> {
        match self.function_of(request_id) {
            Some(f) => self
                .codec
                .decode_body(bytes, Body::Return(f.returns.as_ref()), &self.types),
            None => self.codec.decode::<Value>(bytes),
        }
    }

    fn decode_err(&self, ordinal: u16, bytes: &[u8]) -> Result<Value, RuntimeError> {
        match self.error_of(ordinal) {
            Some(e) => self
                .codec
                .decode_body(bytes, Body::Fields(&e.fields), &self.types),
            None => self.codec.decode::<Value>(bytes),
        }
    }
}

/// A forwarded call in flight: when the inner call settles, answer the outer one.
struct ForwardCont {
    outer_conn: String,
    outer_request_id: u64,
    via: String,
}

/// A read-only view of one live connection.
pub struct WireInfo<'a> {
    pub client_id: &'a str,
    pub server_id: &'a str,
    pub client_name: &'a str,
    pub server_name: &'a str,
    pub fn_names: Vec<&'a str>,
    pub envelope: WireEnvelope,
    pub codec: Codec,
    pub error: Option<&'a str>,
    pub dead: bool,
    /// The protocol's functions, in order.
    pub functions: &'a [FnShape],
    /// Every type the project declares.
    pub types: &'a [TypeDef],
    /// The server's schema's errors.
    pub errors: &'a [ErrorShape],
    /// request id → index into `functions`.
    pub fn_of: &'a HashMap<u64, usize>,
}

pub struct Engine {
    clock: Clock<Event>,
    rng: Mulberry32,
    wires: BTreeMap<String, Wire>,
    next_request_id: u64,
    results: HashMap<u64, CallResult>,
    forwards: HashMap<u64, ForwardCont>,
    forwarding: HashSet<String>,
    /// Requests issued and not yet settled — the timeout only fires for these.
    in_flight: HashSet<u64>,
    /// request id → the clock handle of its pending timeout, so settling a call
    /// early cancels it (otherwise a far-future timeout keeps the sim "busy").
    timeouts: HashMap<u64, u64>,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    pub fn new() -> Self {
        Self {
            clock: Clock::new(),
            rng: Mulberry32::new(1),
            wires: BTreeMap::new(),
            next_request_id: 0,
            results: HashMap::new(),
            forwards: HashMap::new(),
            forwarding: HashSet::new(),
            in_flight: HashSet::new(),
            timeouts: HashMap::new(),
        }
    }

    // ── session wiring ───────────────────────────────────────────────────

    /// Match the live wire set to `session.connections`: open the ones that
    /// appeared, close the ones that vanished, leave the rest running.
    pub fn sync(&mut self, session: &Session) {
        let want: HashSet<&str> = session.connections.iter().map(|c| c.id.as_str()).collect();
        self.wires.retain(|id, _| want.contains(id.as_str()));
        for conn in &session.connections {
            if self.wires.contains_key(&conn.id) {
                continue;
            }
            let wire = self.connect(session, conn);
            self.wires.insert(conn.id.clone(), wire);
        }
    }

    /// Close every wire and re-open from scratch, re-seeding the fault RNG so a
    /// stepped run from `session.seed` is reproducible. The clock keeps running
    /// (time doesn't jump back on a schema / latency edit).
    pub fn rebuild(&mut self, session: &Session) {
        self.wires.clear();
        self.forwards.clear();
        self.forwarding.clear();
        self.in_flight.clear();
        self.timeouts.clear();
        self.rng = Mulberry32::new(session.seed);
        self.sync(session);
    }

    fn connect(&mut self, session: &Session, conn: &Connection) -> Wire {
        let client = session
            .instance(&conn.client_id)
            .expect("connect: client instance exists");
        let server = session
            .instance(&conn.server_id)
            .expect("connect: server instance exists");
        let (schema, proto) = find_protocol(&session.shape, &server.schema_ns, &server.protocol)
            .expect("connect: the server's protocol is compiled");

        let mut channel = Channel::new(client.name.clone(), server.name.clone());
        channel.set_latency(session.latency_ms);
        *channel.faults_mut() = conn.faults.clone();

        let behaviors = build_behaviors(server, proto, schema);

        // Envelope: the connection's choice, else the protocol's. Codec: the
        // connection's. JSON-RPC is a JSON text envelope — it can't carry a
        // MessagePack or `comline.packed@1` body, so those pairs are refused.
        // A comline.call@2 frame names its protocol by its number on the
        // connection: its position among every protocol in the package.
        let number = protocol_number(&session.shape, &server.schema_ns, &server.protocol);
        let envelope = match conn.envelope {
            EnvelopeChoice::Auto => match proto.envelope {
                ShapeEnvelope::Jsonrpc => WireEnvelope::Jsonrpc,
                ShapeEnvelope::Call1 => WireEnvelope::Call1,
                ShapeEnvelope::Call2 => WireEnvelope::Call2(number),
                ShapeEnvelope::Call3 => WireEnvelope::Call3(number),
            },
            EnvelopeChoice::Call1 => WireEnvelope::Call1,
            EnvelopeChoice::Call2 => WireEnvelope::Call2(number),
            EnvelopeChoice::Call3 => WireEnvelope::Call3(number),
            EnvelopeChoice::Jsonrpc => WireEnvelope::Jsonrpc,
        };
        let codec = conn.wire_format;
        let bad_combo = envelope == WireEnvelope::Jsonrpc && codec != Codec::Json;

        // `comline.handshake@2`, when the package runs it on a connection envelope and
        // both ends carry a `Hello`: the runtime's own exchange, each message
        // a frame, judged by its rules (a stale end may still connect,
        // degraded, or be refused with a reason).
        let handshake2 = match (&client.hello, &server.hello, envelope) {
            (Some(c), Some(s), WireEnvelope::Call2(_) | WireEnvelope::Call3(_)) => {
                let params = session
                    .shape
                    .connection
                    .as_ref()
                    .and_then(|c| serde_json::to_value(&c.params).ok())
                    .and_then(|p| serde_json::from_value::<Params>(p).ok())
                    .unwrap_or_default();
                Some(handshake2_exchange(params, c, s))
            }
            _ => None,
        };
        let mut negotiated = None;

        // Handshake: record a frame each way (the inspector shows them) and
        // refuse on a mismatch. The two ends always agree on codec + envelope, so
        // only the IR hash can disagree — the version-skew demo. A partition
        // cuts the handshake too → also a refusal.
        let error = if let Some(exchange) = handshake2 {
            let mut cut = false;
            for (dir, message) in &exchange.messages {
                cut |= matches!(
                    channel.send(*dir, message, 0.0, &mut self.rng),
                    SendOutcome::Dropped
                );
            }
            if bad_combo {
                Some("the jsonrpc@1 envelope requires the json codec".to_string())
            } else if cut {
                Some("handshake".to_string())
            } else {
                match exchange.result {
                    Ok(agreed) => {
                        negotiated = Some(agreed);
                        None
                    }
                    Err(r) => Some(refusal_text(&r)),
                }
            }
        } else {
            let c_hs = handshake_frame(&client.ir_hash, codec.name(), envelope.name());
            let s_hs = handshake_frame(&server.ir_hash, codec.name(), envelope.name());
            let c = channel.send(Direction::Request, &c_hs, 0.0, &mut self.rng);
            let s = channel.send(Direction::Response, &s_hs, 0.0, &mut self.rng);
            let cut = matches!(c, SendOutcome::Dropped) || matches!(s, SendOutcome::Dropped);
            if bad_combo {
                Some("the jsonrpc@1 envelope requires the json codec".to_string())
            } else if cut || client.ir_hash != server.ir_hash {
                Some("handshake".to_string())
            } else {
                None
            }
        };

        Wire {
            channel,
            dispatch: GenericDispatch::new(proto.clone()),
            behaviors,
            client_id: client.id.clone(),
            server_id: server.id.clone(),
            client_name: client.name.clone(),
            server_name: server.name.clone(),
            envelope,
            codec,
            types: session
                .shape
                .schemas
                .iter()
                .flat_map(|s| s.types.iter().cloned())
                .collect(),
            errors: schema.errors.clone(),
            fn_of: HashMap::new(),
            error,
            timeout_ms: session.call_timeout_ms.max(0.0),
            dead: false,
            negotiated,
            protocol_number: number,
        }
    }

    // ── knobs ────────────────────────────────────────────────────────────

    /// Swap a live server behaviour; takes effect on the next call.
    pub fn set_behavior(
        &mut self,
        conn_id: &str,
        fn_name: &str,
        kind: BehaviorKind,
        config: &Value,
        schema: &SchemaShape,
    ) -> Result<(), String> {
        let wire = self
            .wires
            .get_mut(conn_id)
            .ok_or_else(|| format!("no connection {conn_id}"))?;
        let function = wire
            .dispatch
            .protocol()
            .functions
            .iter()
            .find(|f| f.name == fn_name)
            .ok_or_else(|| format!("no function {fn_name}"))?
            .clone();
        wire.behaviors
            .insert(fn_name.to_string(), kind.make(config, &function, schema));
        Ok(())
    }

    /// Replace a live connection's fault spec (edited in the inspector, no
    /// reconnect).
    pub fn set_faults(&mut self, conn_id: &str, spec: FaultSpec) {
        if let Some(wire) = self.wires.get_mut(conn_id) {
            *wire.channel.faults_mut() = spec;
        }
    }

    /// Re-seed the fault RNG.
    pub fn set_seed(&mut self, seed: u32) {
        self.rng = Mulberry32::new(seed);
    }

    // ── observation ──────────────────────────────────────────────────────

    pub fn now(&self) -> f64 {
        self.clock.now()
    }

    pub fn pending(&self) -> usize {
        self.clock.pending()
    }

    pub fn result(&self, request_id: u64) -> Option<&CallResult> {
        self.results.get(&request_id)
    }

    pub fn tap(&self, conn_id: &str) -> Option<&Tap> {
        self.wires.get(conn_id).map(|w| &w.channel.tap)
    }

    /// Why a connection was refused, if it was.
    pub fn connection_error(&self, conn_id: &str) -> Option<&str> {
        self.wires.get(conn_id).and_then(|w| w.error.as_deref())
    }

    /// True once a call on this connection has timed out — it is desynced and
    /// must be reopened ([`Engine::rebuild`]).
    pub fn connection_dead(&self, conn_id: &str) -> bool {
        self.wires.get(conn_id).is_some_and(|w| w.dead)
    }

    /// The endpoint names, function names and status of a live connection — what
    /// the frame inspector needs to decode its frames.
    pub fn wire_info(&self, conn_id: &str) -> Option<WireInfo<'_>> {
        let w = self.wires.get(conn_id)?;
        Some(WireInfo {
            client_id: &w.client_id,
            server_id: &w.server_id,
            client_name: &w.client_name,
            server_name: &w.server_name,
            fn_names: w
                .dispatch
                .protocol()
                .functions
                .iter()
                .map(|f| f.name.as_str())
                .collect(),
            envelope: w.envelope,
            codec: w.codec,
            error: w.error.as_deref(),
            dead: w.dead,
            functions: &w.dispatch.protocol().functions,
            types: &w.types,
            errors: &w.errors,
            fn_of: &w.fn_of,
        })
    }

    pub fn connection_ids(&self) -> impl Iterator<Item = &str> {
        self.wires.keys().map(String::as_str)
    }

    /// The connections `instance_id` is an end of.
    pub fn connections_for_instance(&self, instance_id: &str) -> Vec<String> {
        self.wires
            .iter()
            .filter(|(_, w)| w.client_id == instance_id || w.server_id == instance_id)
            .map(|(id, _)| id.clone())
            .collect()
    }

    // ── driving ──────────────────────────────────────────────────────────

    /// Frame a call on `conn_id` to `fn_name` and put the request on the wire.
    /// Returns the request id. `Err` if the connection is unknown or refused, or
    /// the protocol has no such function.
    pub fn call(
        &mut self,
        conn_id: &str,
        fn_name: &str,
        params: &Value,
    ) -> Result<u64, RuntimeError> {
        let wire = self.wires
            .get_mut(conn_id)
            .ok_or(RuntimeError::closed(TransportOp::Send))?;
        if wire.error.is_some() {
            return Err(RuntimeError::Handshake {
                cause: HandshakeCause::Other,
            });
        }
        if wire.dead {
            return Err(RuntimeError::Timeout);
        }
        let (index, function) = wire
            .dispatch
            .protocol()
            .functions
            .iter()
            .enumerate()
            .find(|(_, f)| f.name == fn_name)
            .ok_or(RuntimeError::UnknownCall)?;
        let call_id = function.call_id();
        // `comline.handshake@2`'s `degrade`: a call the server lacks fails here, and
        // never reaches the wire.
        if let Some(negotiated) = &wire.negotiated {
            negotiated.check_call(wire.protocol_number, call_id)?;
        }
        let one_way = function.oneway;
        let timeout_ms = wire.timeout_ms;

        // The body first, laid out by the function's arguments; the envelope
        // then carries it as it is.
        let mut body = Vec::new();
        wire.codec
            .encode_body(params, Body::Args(&function.args), &wire.types, &mut body)?;
        let mut frame = Vec::new();
        let id = self.next_request_id + 1;
        wire.envelope
            .encode_request(call_id, fn_name, id, one_way, &body, &mut frame);
        self.next_request_id = id;
        wire.fn_of.insert(id, index);

        self.emit(conn_id, Direction::Request, frame);
        if one_way {
            self.results.insert(id, CallResult::Ok(Value::Null));
        } else {
            self.in_flight.insert(id);
            if timeout_ms > 0.0 {
                let handle = self.clock.schedule(
                    timeout_ms,
                    Event::Timeout {
                        conn: conn_id.to_string(),
                        request_id: id,
                    },
                );
                self.timeouts.insert(id, handle);
            }
        }
        Ok(id)
    }

    /// Run until the event queue is empty.
    pub fn run(&mut self) {
        while let Some(ev) = self.clock.pop_next() {
            self.apply(ev);
        }
    }

    /// Fire the single earliest event. `false` if the queue was empty.
    pub fn step(&mut self) -> bool {
        match self.clock.pop_next() {
            Some(ev) => {
                self.apply(ev);
                true
            }
            None => false,
        }
    }

    /// Advance virtual time by `ms`, firing every event that comes due within the
    /// window (including ones scheduled while firing), then park at the edge.
    pub fn advance(&mut self, ms: f64) {
        let until = self.clock.now() + ms.max(0.0);
        while self.clock.peek_due().is_some_and(|t| t <= until) {
            let ev = self.clock.pop_next().unwrap();
            self.apply(ev);
        }
        self.clock.park_at_least(until);
    }

    // ── internals ────────────────────────────────────────────────────────

    fn apply(&mut self, ev: Event) {
        match ev {
            Event::DeliverToServer { conn, frame } => self.serve(&conn, &frame),
            Event::DeliverToClient { conn, frame } => self.receive(&conn, &frame),
            Event::FlushReorder { conn, dir } => {
                if let Some(wire) = self.wires.get_mut(&conn) {
                    for f in wire.channel.flush_reorder(&mut self.rng) {
                        self.clock
                            .schedule(0.0, deliver_event(conn.clone(), dir, f));
                    }
                }
            }
            Event::CompleteReply {
                conn,
                request_id,
                outcome,
            } => self.reply_now(&conn, request_id, outcome),
            Event::Timeout { conn, request_id } => self.time_out(&conn, request_id),
        }
    }

    /// Hand a frame to a connection's channel and schedule whatever it decided.
    fn emit(&mut self, conn_id: &str, dir: Direction, frame: Vec<u8>) {
        let now = self.clock.now();
        let Some(wire) = self.wires.get_mut(conn_id) else {
            return;
        };
        let outcome = wire.channel.send(dir, &frame, now, &mut self.rng);
        match outcome {
            SendOutcome::Dropped => {}
            SendOutcome::Deliver { frames, delay_ms } => {
                for f in frames {
                    self.clock
                        .schedule(delay_ms, deliver_event(conn_id.to_string(), dir, f));
                }
            }
            SendOutcome::Buffered { schedule_flush } => {
                if schedule_flush {
                    self.clock.schedule(
                        REORDER_FLUSH_MS,
                        Event::FlushReorder {
                            conn: conn_id.to_string(),
                            dir,
                        },
                    );
                }
            }
        }
    }

    /// Server side: decode the request, run its behaviour, act on the step.
    fn serve(&mut self, conn_id: &str, request_frame: &[u8]) {
        let Some(wire) = self.wires.get_mut(conn_id) else {
            return;
        };
        let Some(req) = wire.envelope.decode_request(request_frame) else {
            return;
        };
        let request_id = req.request_id;
        let step = match wire.dispatch.dispatch(
            req.call,
            req.params,
            &wire.codec,
            &wire.types,
            &mut wire.behaviors,
        ) {
            Ok(step) => step,
            Err(_) => return,
        };

        match step {
            BehaviorStep::Now(outcome) => self.reply_now(conn_id, request_id, outcome),
            BehaviorStep::After { delay_ms, outcome } => {
                self.clock.schedule(
                    delay_ms,
                    Event::CompleteReply {
                        conn: conn_id.to_string(),
                        request_id,
                        outcome,
                    },
                );
            }
            BehaviorStep::Hang => {}
            BehaviorStep::Forward {
                via,
                target_fn,
                params,
            } => self.begin_forward(conn_id, request_id, via, target_fn, params),
        }
    }

    /// Client side: decode the response frame and settle the matching call.
    fn receive(&mut self, conn_id: &str, response_frame: &[u8]) {
        let Some(wire) = self.wires.get(conn_id) else {
            return;
        };
        let Some((request_id, outcome)) = wire.envelope.decode_response(response_frame) else {
            return;
        };
        let result = match outcome {
            Outcome::Ok(payload) => match wire.decode_ok(request_id, payload) {
                Ok(value) => CallResult::Ok(value),
                Err(_) => CallResult::Undecodable("ok body did not decode".into()),
            },
            Outcome::Err { id, body } => {
                let body = if body.is_empty() {
                    Value::Null
                } else {
                    wire.decode_err(id, body).unwrap_or(Value::Null)
                };
                CallResult::Err { ordinal: id, body }
            }
            Outcome::Fault => CallResult::Fault,
        };
        self.settle(request_id, result);
    }

    /// Frame `outcome` as a response to `request_id` on `conn_id` and send it.
    fn reply_now(&mut self, conn_id: &str, request_id: u64, outcome: SimOutcome) {
        let Some(wire) = self.wires.get(conn_id) else {
            return;
        };
        let envelope = wire.envelope;
        let mut resp = Vec::new();
        let mut note = None;
        // A behaviour's value that the wire format can't carry — under
        // `comline.packed@1`, one that isn't the declared type — is the provider
        // failing, so it goes out as a fault rather than leaving the call to
        // hang.
        let unencodable = |what: &str| {
            Some(format!(
                "the {what} doesn't fit the schema, so {} can't encode it",
                wire.codec.name()
            ))
        };
        match outcome {
            SimOutcome::Ok(value) => {
                let mut body = Vec::new();
                if wire.encode_ok(request_id, &value, &mut body).is_ok() {
                    envelope.encode_response_ok(request_id, &body, &mut resp);
                } else {
                    envelope.encode_response_fault(request_id, &mut resp);
                    note = unencodable("reply");
                }
            }
            SimOutcome::Err { ordinal, data } => {
                let mut body = Vec::new();
                if wire.encode_err(ordinal, &data, &mut body).is_ok() {
                    envelope.encode_response_err(request_id, ordinal, &body, &mut resp);
                } else {
                    envelope.encode_response_fault(request_id, &mut resp);
                    note = unencodable("error's data");
                }
            }
            SimOutcome::Fault { note: why } => {
                envelope.encode_response_fault(request_id, &mut resp);
                note = why;
            }
            SimOutcome::None => return,
        }
        self.emit(conn_id, Direction::Response, resp);
        // The wire carries no reason for a fault; the provider's log does.
        // `emit` records exactly one frame per call, so the reason belongs on
        // the last one.
        if let Some(note) = note {
            if let Some(frame) = self
                .wires
                .get_mut(conn_id)
                .and_then(|w| w.channel.tap.frames.last_mut())
            {
                frame.note = Some(note);
            }
        }
    }

    /// Settle a call — either resume the forward waiting on it, or record it.
    /// First settlement wins: a late frame after a timeout is ignored.
    fn settle(&mut self, request_id: u64, result: CallResult) {
        if !self.in_flight.remove(&request_id) {
            return;
        }
        if let Some(handle) = self.timeouts.remove(&request_id) {
            self.clock.cancel(handle);
        }
        if let Some(cont) = self.forwards.remove(&request_id) {
            self.forwarding.remove(&cont.via);
            let outcome = match result {
                CallResult::Ok(value) => SimOutcome::Ok(value),
                CallResult::Err { ordinal, body } => SimOutcome::Err {
                    ordinal,
                    data: body,
                },
                // The upstream gave us nothing we can relay. Before the fault
                // channel this fabricated `ordinal: 0`, which the outer
                // caller's client decodes as whichever error happens to hold
                // that ordinal — a wrong answer, not a failure.
                CallResult::Fault => SimOutcome::fault(format!("forward: {} faulted", cont.via)),
                CallResult::Undecodable(why) => SimOutcome::fault(format!(
                    "forward: {}'s reply did not decode ({why})",
                    cont.via
                )),
                CallResult::Timeout => {
                    SimOutcome::fault(format!("forward: {} timed out", cont.via))
                }
            };
            self.reply_now(&cont.outer_conn, cont.outer_request_id, outcome);
        } else {
            self.results.insert(request_id, result);
        }
    }

    /// A call's timeout window elapsed: if it is still in flight, time it out and
    /// leave its wire `dead`.
    fn time_out(&mut self, conn_id: &str, request_id: u64) {
        if !self.in_flight.contains(&request_id) {
            return;
        }
        self.timeouts.remove(&request_id); // this event *is* the timeout — nothing to cancel
        if let Some(wire) = self.wires.get_mut(conn_id) {
            wire.dead = true;
        }
        self.settle(request_id, CallResult::Timeout);
    }

    /// Relay the outer call on `via`, then answer it with the inner outcome.
    fn begin_forward(
        &mut self,
        outer_conn: &str,
        outer_request_id: u64,
        via: String,
        target_fn: String,
        params: Value,
    ) {
        let refusal = match self.wires.get(&via) {
            None => Some(format!("forward: no connection {via}")),
            Some(w) if w.error.is_some() => Some(format!(
                "forward: {via} refused ({})",
                w.error.as_deref().unwrap()
            )),
            _ if self.forwarding.contains(&via) => Some("forwarding cycle".to_string()),
            _ => None,
        };
        if let Some(message) = refusal {
            self.reply_now(outer_conn, outer_request_id, SimOutcome::fault(message));
            return;
        }

        self.forwarding.insert(via.clone());
        match self.call(&via, &target_fn, &params) {
            Ok(inner_id) => {
                self.forwards.insert(
                    inner_id,
                    ForwardCont {
                        outer_conn: outer_conn.to_string(),
                        outer_request_id,
                        via,
                    },
                );
            }
            Err(_) => {
                self.forwarding.remove(&via);
                self.reply_now(
                    outer_conn,
                    outer_request_id,
                    SimOutcome::fault(format!("forward: {via} has no {target_fn}")),
                );
            }
        }
    }
}

/// The server's per-function behaviour map for a fresh wire. Falls back to
/// `reply` with an empty config for a function the instance never seeded
/// (shouldn't happen — `Session` seeds every one).
fn build_behaviors(server: &Instance, proto: &ProtocolShape, schema: &SchemaShape) -> BehaviorMap {
    proto
        .functions
        .iter()
        .map(|f| {
            let (kind, config) = match server.behaviors.get(&f.name) {
                Some(setting) => (setting.kind, setting.config.clone()),
                None => (BehaviorKind::Reply, json!({})),
            };
            (f.name.clone(), kind.make(&config, f, schema))
        })
        .collect()
}

/// The envelope / codec combinations the compare panel runs (2g). JSON-RPC pairs
/// only with JSON.
pub const TRANSPORT_MATRIX: [(EnvelopeChoice, Codec); 10] = [
    (EnvelopeChoice::Call3, Codec::Packed),
    (EnvelopeChoice::Call3, Codec::Json),
    (EnvelopeChoice::Call3, Codec::Msgpack),
    (EnvelopeChoice::Call2, Codec::Packed),
    (EnvelopeChoice::Call2, Codec::Json),
    (EnvelopeChoice::Call2, Codec::Msgpack),
    (EnvelopeChoice::Call1, Codec::Packed),
    (EnvelopeChoice::Call1, Codec::Json),
    (EnvelopeChoice::Call1, Codec::Msgpack),
    (EnvelopeChoice::Jsonrpc, Codec::Json),
];

/// One combo's run: its label, the frame log, and the settled call outcome.
pub struct MatrixRun {
    pub label: String,
    pub frames: Vec<crate::frame::Frame>,
    pub result: Option<CallResult>,
}

/// Run the same call on connection `conn_id` over each transport combo, on a
/// throwaway engine per combo (so the session isn't disturbed). The decoded
/// bodies should match across all of them — divergence is an envelope / codec bug.
pub fn compare_transports(
    session: &Session,
    conn_id: &str,
    fn_name: &str,
    params: &Value,
) -> Vec<MatrixRun> {
    TRANSPORT_MATRIX
        .iter()
        .map(|&(envelope, codec)| {
            let mut s = session.clone();
            s.set_transport(conn_id, envelope, codec);
            let mut engine = Engine::new();
            engine.rebuild(&s);
            let id = engine.call(conn_id, fn_name, params).ok();
            engine.run();
            MatrixRun {
                label: format!("{}/{}", envelope_label(envelope), codec.label()),
                frames: engine
                    .tap(conn_id)
                    .map(|t| t.frames.clone())
                    .unwrap_or_default(),
                result: id.and_then(|id| engine.result(id).cloned()),
            }
        })
        .collect()
}

fn envelope_label(f: EnvelopeChoice) -> &'static str {
    match f {
        EnvelopeChoice::Jsonrpc => "jsonrpc@1",
        EnvelopeChoice::Call2 => "comline.call@2",
        EnvelopeChoice::Call3 => "comline.call@3",
        _ => "comline.call@1",
    }
}

/// A `comline.handshake@2` exchange between a client and a server, run to its end.
struct Handshake2Exchange {
    /// Each message, in the order sent, with its direction.
    messages: Vec<(Direction, Vec<u8>)>,
    /// What the client end agreed, or why the connection was refused.
    result: Result<Negotiated, Refusal>,
}

/// Run `comline.handshake@2` between a client sending the `Hello` `client` (hex) and a
/// server sending `server`, both with `params`, through the runtime's sans-IO
/// [`V2`]: `offer` (the client offers, the server answers, the client
/// gives its verdict) or `symmetric` (both send a `Hello` and a verdict).
fn handshake2_exchange(params: Params, client: &str, server: &str) -> Handshake2Exchange {
    let end = |hex: &str| decode_hello(hex).map(|hello| V2::new(params, hello));
    let (Some(c), Some(s)) = (end(client), end(server)) else {
        return Handshake2Exchange {
            messages: vec![],
            result: Err(Refusal {
                reason: comline_runtime::contract::Reason::Malformed,
                side: Side::Initiator,
                protocol: None,
            }),
        };
    };
    let mut messages = vec![];
    let c_hello = c.hello_message().to_bytes();
    messages.push((Direction::Request, c_hello.clone()));
    let result = match params.exchange {
        Exchange::Offer => {
            let answer = s.answer_offer(&c_hello);
            let answer_bytes = answer
                .reply
                .as_ref()
                .map(Message::to_bytes)
                .unwrap_or_default();
            messages.push((Direction::Response, answer_bytes.clone()));
            let concluded = c.conclude_answer(&answer_bytes);
            let verdict = concluded.reply.as_ref().map(Message::to_bytes);
            if let Some(verdict) = &verdict {
                messages.push((Direction::Request, verdict.clone()));
            }
            match (answer.result, concluded.result, verdict) {
                (Err(r), _, _) | (_, Err(r), _) => Err(r),
                (Ok(server_agreed), Ok(client_agreed), Some(verdict)) => {
                    V2::finish(Side::Responder, server_agreed, &verdict)
                        .map(|_| client_agreed)
                }
                (Ok(_), Ok(client_agreed), None) => Ok(client_agreed),
            }
        }
        Exchange::Symmetric => {
            let s_hello = s.hello_message().to_bytes();
            messages.push((Direction::Response, s_hello.clone()));
            let c_step = c.judge_hello(Side::Initiator, &s_hello);
            let s_step = s.judge_hello(Side::Responder, &c_hello);
            let c_verdict = c_step
                .reply
                .as_ref()
                .map(Message::to_bytes)
                .unwrap_or_default();
            let s_verdict = s_step
                .reply
                .as_ref()
                .map(Message::to_bytes)
                .unwrap_or_default();
            messages.push((Direction::Request, c_verdict.clone()));
            messages.push((Direction::Response, s_verdict.clone()));
            match (c_step.result, s_step.result) {
                (Ok(c_agreed), Ok(s_agreed)) => {
                    V2::finish(Side::Responder, s_agreed, &c_verdict)
                        .and_then(|_| V2::finish(Side::Initiator, c_agreed, &s_verdict))
                }
                (Err(r), _) | (_, Err(r)) => Err(r),
            }
        }
    };
    Handshake2Exchange { messages, result }
}

/// A `comline.handshake@2` refusal as the connection's error: `handshake`, then why
/// and which end refused, as the runtime reports it.
fn refusal_text(r: &Refusal) -> String {
    let reason = serde_json::to_value(r.reason)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{:?}", r.reason));
    let side = match r.side {
        Side::Initiator => "client",
        Side::Responder => "server",
    };
    match r.protocol {
        Some(p) => format!("handshake: {reason} on protocol {p}, refused by the {side}"),
        None => format!("handshake: {reason}, refused by the {side}"),
    }
}

/// The `comline.handshake@2` `Hello` in `hex`. `None` for anything else, a `Hello`
/// in a format this runtime doesn't read included.
pub(crate) fn decode_hello(hex: &str) -> Option<Hello> {
    match Message::decode(&from_hex(hex)?).ok()? {
        Message::Hello(hello) => Some(hello),
        _ => None,
    }
}

/// `"0a1b..."` as bytes; `None` for anything that isn't hex.
fn from_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect()
}

/// A 31-byte handshake frame carrying the instance's IR hash and the connection's
/// wire-format / envelope names (hashed in).
fn handshake_frame(ir_hash: &str, wire_format: &str, envelope: &str) -> Vec<u8> {
    let hash = ir_hash
        .strip_prefix("0x")
        .and_then(|h| u64::from_str_radix(h, 16).ok())
        .unwrap_or(0);
    let mut buf = Vec::new();
    HandshakeFrame::new(hash, wire_format, envelope, 0).encode(&mut buf);
    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use comline_runtime::contract::UnavailableCause;
    use crate::faults::FaultDir;
    use crate::fixtures::{self as chat, CONN};
    use crate::frame::FrameKind;
    use crate::model::{InstanceSpec, Placement, Role};
    use serde_json::json;

    fn hello() -> Value {
        json!({ "body": "HELLO", "seq": 1 })
    }

    fn client_instance(spec_role: Role) -> InstanceSpec {
        InstanceSpec {
            schema_ns: "chat".into(),
            protocol: "Chat".into(),
            role: spec_role,
        }
    }

    /// The tap frames past the two handshake frames a clean connect records.
    fn payload_frames(engine: &Engine, conn: &str) -> Vec<crate::frame::Frame> {
        engine
            .tap(conn)
            .unwrap()
            .frames
            .iter()
            .filter(|f| f.kind != FrameKind::Handshake)
            .cloned()
            .collect()
    }

    #[test]
    fn a_connect_records_a_handshake_each_way() {
        let e = chat::engine();
        let frames = &e.tap(CONN).unwrap().frames;
        assert_eq!(frames.len(), 2);
        assert!(frames.iter().all(|f| f.kind == FrameKind::Handshake));
        assert_eq!(
            (frames[0].from.as_str(), frames[0].to.as_str()),
            ("chat-2", "chat-1")
        );
        assert_eq!(
            (frames[1].from.as_str(), frames[1].to.as_str()),
            ("chat-1", "chat-2")
        );
        assert!(e.connection_error(CONN).is_none());
    }

    #[test]
    fn a_call_round_trips_over_the_real_contract() {
        let mut e = chat::engine();
        let id = e.call(CONN, "send", &json!(["hi"])).unwrap();
        assert_eq!(e.result(id), None);

        e.run();

        assert_eq!(e.result(id), Some(&CallResult::Ok(hello())));
        let p = payload_frames(&e, CONN);
        assert_eq!(p.len(), 2, "one request, one response");
        assert_eq!((p[0].from.as_str(), p[0].to.as_str()), ("chat-2", "chat-1"));
        assert_eq!((p[1].from.as_str(), p[1].to.as_str()), ("chat-1", "chat-2"));
    }

    #[test]
    fn an_unknown_or_missing_function_rejects_a_call() {
        let mut e = chat::engine();
        assert_eq!(
            e.call("nope", "send", &json!([])).unwrap_err(),
            RuntimeError::closed(TransportOp::Send)
        );
        assert_eq!(
            e.call(CONN, "missing", &json!([])).unwrap_err(),
            RuntimeError::UnknownCall
        );
    }

    #[test]
    fn a_version_skew_refuses_the_handshake() {
        let mut session = chat::session();
        let server_id = session
            .instances
            .iter()
            .find(|i| i.role == Role::Server)
            .unwrap()
            .id
            .clone();
        session
            .instances
            .iter_mut()
            .find(|i| i.id == server_id)
            .unwrap()
            .ir_hash = "0xdifferent".into();

        let mut e = Engine::new();
        e.sync(&session);
        assert_eq!(e.connection_error(CONN), Some("handshake"));
        assert_eq!(
            e.call(CONN, "send", &json!(["hi"])).unwrap_err(),
            RuntimeError::Handshake {
                cause: HandshakeCause::Other
            }
        );
    }

    #[test]
    fn latency_shows_up_as_virtual_time() {
        let mut session = chat::session();
        session.latency_ms = 50.0;
        let mut e = Engine::new();
        e.sync(&session);

        let id = e.call(CONN, "send", &json!(["hi"])).unwrap();
        e.run();
        assert_eq!(e.result(id), Some(&CallResult::Ok(hello())));
        assert_eq!(e.now(), 100.0, "50 ms each way");
    }

    #[test]
    fn a_dropped_request_never_settles_without_a_timeout() {
        let mut session = chat::session();
        session.call_timeout_ms = 0.0; // wait forever — isolate the drop path
        session.connections[0].faults.drop_prob = 1.0;
        session.connections[0].faults.apply_to = FaultDir::Requests;
        let mut e = Engine::new();
        e.sync(&session);

        let id = e.call(CONN, "send", &json!(["hi"])).unwrap();
        e.run();
        assert_eq!(e.result(id), None);
        assert!(payload_frames(&e, CONN)
            .iter()
            .any(|f| f.fault.as_deref() == Some("dropped")));
    }

    #[test]
    fn sync_is_incremental() {
        let mut session = chat::session();
        let mut e = Engine::new();
        e.sync(&session);
        let c1_tap = e.tap(CONN).unwrap() as *const Tap;

        let srv = session
            .instances
            .iter()
            .find(|i| i.role == Role::Server)
            .unwrap()
            .id
            .clone();
        let cli2 = session.add_instance(client_instance(Role::Client), Placement::default());
        let c2 = session.add_connection(&cli2, &srv).unwrap();
        e.sync(&session);

        assert_eq!(
            e.tap(CONN).unwrap() as *const Tap,
            c1_tap,
            "c1 left running"
        );
        assert!(e.tap(&c2).is_some(), "c2 opened");

        session.remove_connection(&c2);
        e.sync(&session);
        assert!(e.tap(&c2).is_none(), "c2 closed");
        assert!(e.tap(CONN).is_some(), "c1 still there");
    }

    #[test]
    fn behaviour_swap_takes_effect_on_the_next_call() {
        // `echo` replies with the arguments, which aren't a `Message`: only a
        // self-describing format carries them.
        let mut session = chat::session();
        session.set_transport(CONN, EnvelopeChoice::Auto, Codec::Json);
        let mut e = Engine::new();
        e.sync(&session);

        e.set_behavior(
            CONN,
            "send",
            BehaviorKind::Echo,
            &json!({}),
            &chat::schema(),
        )
        .unwrap();
        let id = e.call(CONN, "send", &json!(["echo me"])).unwrap();
        e.run();
        assert_eq!(e.result(id), Some(&CallResult::Ok(json!(["echo me"]))));
    }

    #[test]
    fn forward_relays_a_call_to_a_second_connection() {
        let mut session = chat::session(); // chat-1 (srv, replies HELLO), chat-2 (cli), c1
        let backend = session
            .instances
            .iter()
            .find(|i| i.role == Role::Server)
            .unwrap()
            .id
            .clone();

        let gw_client = session.add_instance(client_instance(Role::Client), Placement::default());
        let c_gw_backend = session.add_connection(&gw_client, &backend).unwrap();

        let gw_server = session.add_instance(client_instance(Role::Server), Placement::default());
        let outer_client =
            session.add_instance(client_instance(Role::Client), Placement::default());
        let c_outer = session.add_connection(&outer_client, &gw_server).unwrap();
        session
            .set_behavior(
                &gw_server,
                "send",
                BehaviorKind::Forward,
                Some(json!({ "viaConnectionId": c_gw_backend, "targetFn": "send" })),
            )
            .unwrap();

        let mut e = Engine::new();
        e.sync(&session);
        let id = e.call(&c_outer, "send", &json!(["relay me"])).unwrap();
        e.run();

        assert_eq!(e.result(id), Some(&CallResult::Ok(hello())));
    }

    #[test]
    fn a_forwarding_cycle_is_refused() {
        let mut session = Session::empty(chat::shape());
        let g1s = session.add_instance(client_instance(Role::Server), Placement::default());
        let g1c = session.add_instance(client_instance(Role::Client), Placement::default());
        let g2s = session.add_instance(client_instance(Role::Server), Placement::default());
        let g2c = session.add_instance(client_instance(Role::Client), Placement::default());
        let client = session.add_instance(client_instance(Role::Client), Placement::default());

        let c1_to_g2 = session.add_connection(&g1c, &g2s).unwrap();
        let c2_to_g1 = session.add_connection(&g2c, &g1s).unwrap();
        let c_in = session.add_connection(&client, &g1s).unwrap();

        session
            .set_behavior(
                &g1s,
                "send",
                BehaviorKind::Forward,
                Some(json!({ "viaConnectionId": c1_to_g2, "targetFn": "send" })),
            )
            .unwrap();
        session
            .set_behavior(
                &g2s,
                "send",
                BehaviorKind::Forward,
                Some(json!({ "viaConnectionId": c2_to_g1, "targetFn": "send" })),
            )
            .unwrap();

        let mut e = Engine::new();
        e.sync(&session);
        let id = e.call(&c_in, "send", &json!(["loop"])).unwrap();
        e.run();

        // The caller sees a fault — not `ordinal: 0`, which its client would
        // have decoded as whichever declared error happened to hold it.
        assert_eq!(e.result(id), Some(&CallResult::Fault));

        // The reason is not on the wire, but it is on the frames. The refusal
        // happens at the innermost hop; each outer hop relays it as a fault of
        // its own, naming the connection that failed it.
        let notes = |conn: &str| -> Vec<String> {
            e.tap(conn)
                .unwrap()
                .frames
                .iter()
                .filter_map(|f| f.note.clone())
                .collect()
        };
        assert_eq!(notes(&c2_to_g1), ["forwarding cycle"]);
        assert_eq!(notes(&c1_to_g2), [format!("forward: {c2_to_g1} faulted")]);
        assert_eq!(notes(&c_in), [format!("forward: {c1_to_g2} faulted")]);
    }

    #[test]
    fn reseeding_keeps_a_run_reproducible() {
        let frames_for = |seed| {
            let mut session = chat::session();
            session.seed = seed;
            session.connections[0].faults.corrupt_prob = 0.5;
            let mut e = Engine::new();
            e.rebuild(&session);
            for _ in 0..8 {
                let _ = e.call(CONN, "send", &json!(["hi"]));
                e.run();
            }
            e.tap(CONN)
                .unwrap()
                .frames
                .iter()
                .map(|f| (f.bytes.clone(), f.fault.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(frames_for(7), frames_for(7));
        assert_ne!(frames_for(7), frames_for(8));
    }

    #[test]
    fn a_dropped_reply_times_the_call_out_and_kills_the_wire() {
        let mut session = chat::session();
        session.call_timeout_ms = 120.0;
        session.connections[0].faults.drop_prob = 1.0;
        session.connections[0].faults.apply_to = FaultDir::Responses;
        let mut e = Engine::new();
        e.sync(&session);

        let id = e.call(CONN, "send", &json!(["x"])).unwrap();
        e.run();

        assert_eq!(e.result(id), Some(&CallResult::Timeout));
        assert!(e.connection_dead(CONN));
        assert_eq!(e.now(), 120.0, "settled at the timeout instant");
        // a dead wire fails every later call fast
        assert_eq!(
            e.call(CONN, "send", &json!(["y"])).unwrap_err(),
            RuntimeError::Timeout
        );
    }

    #[test]
    fn rebuild_recovers_a_dead_wire() {
        let mut session = chat::session();
        session.call_timeout_ms = 120.0;
        session.connections[0].faults.drop_prob = 1.0;
        session.connections[0].faults.apply_to = FaultDir::Responses;
        let mut e = Engine::new();
        e.sync(&session);
        e.call(CONN, "send", &json!(["x"])).unwrap();
        e.run();
        assert!(e.connection_dead(CONN));

        session.connections[0].faults.drop_prob = 0.0;
        e.rebuild(&session);
        assert!(!e.connection_dead(CONN));

        let id = e.call(CONN, "send", &json!(["x"])).unwrap();
        e.run();
        assert_eq!(e.result(id), Some(&CallResult::Ok(hello())));
    }

    #[test]
    fn a_zero_timeout_waits_forever() {
        let mut session = chat::session();
        session.call_timeout_ms = 0.0;
        session.connections[0].faults.drop_prob = 1.0;
        session.connections[0].faults.apply_to = FaultDir::Responses;
        let mut e = Engine::new();
        e.sync(&session);

        let id = e.call(CONN, "send", &json!(["x"])).unwrap();
        e.advance(1_000_000.0);
        assert_eq!(e.result(id), None, "never settles, never dies");
        assert!(!e.connection_dead(CONN));
    }

    #[test]
    fn a_forward_whose_upstream_hangs_times_out_and_kills_both_wires() {
        let mut session = chat::session(); // chat-1 (backend), chat-2, c1
        session.call_timeout_ms = 150.0;
        let backend = session
            .instances
            .iter()
            .find(|i| i.role == Role::Server)
            .unwrap()
            .id
            .clone();
        // make the backend never reply
        session
            .set_behavior(&backend, "send", BehaviorKind::Drop, Some(json!({})))
            .unwrap();

        let gw_client = session.add_instance(client_instance(Role::Client), Placement::default());
        let c_gw_backend = session.add_connection(&gw_client, &backend).unwrap();
        let gw_server = session.add_instance(client_instance(Role::Server), Placement::default());
        let outer_client =
            session.add_instance(client_instance(Role::Client), Placement::default());
        let c_outer = session.add_connection(&outer_client, &gw_server).unwrap();
        session
            .set_behavior(
                &gw_server,
                "send",
                BehaviorKind::Forward,
                Some(json!({ "viaConnectionId": c_gw_backend, "targetFn": "send" })),
            )
            .unwrap();

        let mut e = Engine::new();
        e.sync(&session);
        let id = e.call(&c_outer, "send", &json!(["relay"])).unwrap();
        e.run();

        // the outer client's own timeout fires first (one session-wide window,
        // and it was scheduled before the nested inner call) — same as the TS
        assert_eq!(e.result(id), Some(&CallResult::Timeout));
        assert!(e.connection_dead(&c_outer), "the outer wire is dead");
        assert!(e.connection_dead(&c_gw_backend), "so is the hung upstream");
    }

    // ── envelope / codec matrix (2g) ─────────────────────────────────────

    #[test]
    fn a_call_round_trips_over_every_transport_combo() {
        for (envelope, codec) in TRANSPORT_MATRIX {
            let mut session = chat::session();
            session.set_transport(chat::CONN, envelope, codec);
            let mut e = Engine::new();
            e.sync(&session);
            assert!(
                e.connection_error(chat::CONN).is_none(),
                "{envelope:?}/{codec:?} connected"
            );

            let id = e.call(chat::CONN, "send", &json!(["hi"])).unwrap();
            e.run();
            assert_eq!(
                e.result(id),
                Some(&CallResult::Ok(hello())),
                "{envelope:?}/{codec:?} decoded body"
            );
        }
    }

    #[test]
    fn a_provider_fault_round_trips_over_every_envelope() {
        for (envelope, codec) in TRANSPORT_MATRIX {
            let mut session = chat::session();
            session.set_transport(chat::CONN, envelope, codec);
            let backend = session
                .instances
                .iter()
                .find(|i| i.role == Role::Server)
                .unwrap()
                .id
                .clone();
            // `send` declares no error, so `Raise` does not even apply to it —
            // a fault is the only way it can fail.
            session
                .set_behavior(&backend, "send", BehaviorKind::Fault, Some(json!({})))
                .unwrap();

            let mut e = Engine::new();
            e.sync(&session);
            let id = e.call(chat::CONN, "send", &json!(["hi"])).unwrap();
            e.run();
            assert_eq!(
                e.result(id),
                Some(&CallResult::Fault),
                "{envelope:?}/{codec:?} carried the fault"
            );
        }
    }

    #[test]
    fn a_forwarded_fault_stays_a_fault_instead_of_becoming_ordinal_zero() {
        let mut session = chat::session();
        let backend = session
            .instances
            .iter()
            .find(|i| i.role == Role::Server)
            .unwrap()
            .id
            .clone();
        session
            .set_behavior(&backend, "send", BehaviorKind::Fault, Some(json!({})))
            .unwrap();

        let gw_client = session.add_instance(client_instance(Role::Client), Placement::default());
        let c_gw_backend = session.add_connection(&gw_client, &backend).unwrap();
        let gw_server = session.add_instance(client_instance(Role::Server), Placement::default());
        let outer_client =
            session.add_instance(client_instance(Role::Client), Placement::default());
        let c_outer = session.add_connection(&outer_client, &gw_server).unwrap();
        session
            .set_behavior(
                &gw_server,
                "send",
                BehaviorKind::Forward,
                Some(json!({ "viaConnectionId": c_gw_backend, "targetFn": "send" })),
            )
            .unwrap();

        let mut e = Engine::new();
        e.sync(&session);
        let id = e.call(&c_outer, "send", &json!(["relay"])).unwrap();
        e.run();

        // The gateway has nothing to relay. It must say so as a fault — not as
        // `ordinal: 0`, which the outer client would decode as whichever error
        // happens to hold that ordinal.
        assert_eq!(e.result(id), Some(&CallResult::Fault));
    }

    #[test]
    fn json_rpc_with_msgpack_is_refused() {
        let mut session = chat::session();
        session.set_transport(chat::CONN, EnvelopeChoice::Jsonrpc, Codec::Msgpack);
        let mut e = Engine::new();
        e.sync(&session);
        assert_eq!(
            e.connection_error(chat::CONN),
            Some("the jsonrpc@1 envelope requires the json codec")
        );
    }

    #[test]
    fn compare_transports_agrees_on_the_body_and_differs_on_the_frames() {
        let session = chat::session();
        let runs = compare_transports(&session, chat::CONN, "send", &json!(["hi"]));
        assert_eq!(runs.len(), 10);

        // every combo decodes to the same reply
        for run in &runs {
            assert_eq!(
                run.result,
                Some(CallResult::Ok(hello())),
                "{} body",
                run.label
            );
        }

        // the comline.call@1 + msgpack request frame is shorter than the comline.call@1 +
        // json one, and the json-rpc one is a text frame
        let req_bytes = |label: &str| {
            runs.iter()
                .find(|r| r.label == label)
                .unwrap()
                .frames
                .iter()
                .find(|f| f.kind == FrameKind::Request)
                .unwrap()
                .bytes
                .clone()
        };
        let dg_json = req_bytes("comline.call@1/json");
        let dg_mp = req_bytes("comline.call@1/msgpack");
        let rpc = req_bytes("jsonrpc@1/json");
        let dg2_json = req_bytes("comline.call@2/json");
        let dg_packed = req_bytes("comline.call@1/packed");
        assert!(dg_mp.len() < dg_json.len(), "msgpack is tighter");
        assert!(dg_packed.len() < dg_mp.len(), "comline.packed@1 is tighter still");
        assert_eq!(
            &req_bytes("comline.call@2/packed")[2..],
            &dg_packed[..],
            "the same call frame under comline.call@2"
        );
        // comline.call@2 adds the kind byte and the protocol number, then the same
        // call frame.
        assert_eq!(dg2_json.len(), dg_json.len() + 2);
        assert_eq!(&dg2_json[2..], &dg_json[..]);
        // comline.call@3 writes the kind, the protocol number and the function's
        // wire number as varints, where comline.call@1's call id is a `u16`.
        let dg3_json = req_bytes("comline.call@3/json");
        assert_eq!(dg3_json.len(), dg_json.len() + 1);
        assert_eq!(dg3_json[0], 0, "a request");
        assert_eq!(&dg3_json[3..], &dg_json[2..]);
        assert!(std::str::from_utf8(&rpc)
            .unwrap()
            .contains("\"method\":\"send\""));
    }

    // ── comline.packed@1 ────────────────────────────────────────────────────────

    /// The chat fixture with `send` able to raise `Refused { why: string }`
    /// (ordinal 3), over comline.call@2 + `comline.packed@1`.
    fn packed_session() -> Session {
        let mut session = chat::session();
        let schema = &mut session.shape.schemas[0];
        schema.errors.push(ErrorShape {
            ordinal: 3,
            name: "Refused".into(),
            message: "refused".into(),
            fields: vec![crate::shape::FieldShape {
                name: "why".into(),
                ty: crate::shape::TypeRef::Prim {
                    name: "string".into(),
                },
                optional: false,
            }],
        });
        session.set_transport(CONN, EnvelopeChoice::Call2, Codec::Packed);
        session
    }

    fn server_of(session: &Session) -> String {
        session
            .instances
            .iter()
            .find(|i| i.role == Role::Server)
            .unwrap()
            .id
            .clone()
    }

    #[test]
    fn a_new_connection_speaks_packed() {
        let e = chat::engine();
        assert_eq!(e.wire_info(CONN).unwrap().codec, Codec::Packed);
    }

    #[test]
    fn a_packed_call_settles_with_the_reply() {
        let mut e = Engine::new();
        e.sync(&packed_session());
        assert!(e.connection_error(CONN).is_none());

        let id = e.call(CONN, "send", &json!(["hi"])).unwrap();
        e.run();
        assert_eq!(e.result(id), Some(&CallResult::Ok(hello())));

        // No tags, no names: the request body is the string's length and
        // bytes, the reply's the string then the u64.
        let p = payload_frames(&e, CONN);
        assert!(p[0].bytes.ends_with(b"\x02hi"));
        assert!(!p[1].bytes.windows(4).any(|w| w == b"body"));
    }

    #[test]
    fn a_packed_raised_error_round_trips_its_body() {
        let mut session = packed_session();
        let srv = server_of(&session);
        session
            .set_behavior(
                &srv,
                "send",
                BehaviorKind::Raise,
                Some(json!({ "ordinal": 3, "data": { "why": "nope" } })),
            )
            .unwrap();
        let mut e = Engine::new();
        e.sync(&session);

        let id = e.call(CONN, "send", &json!(["hi"])).unwrap();
        e.run();
        assert_eq!(
            e.result(id),
            Some(&CallResult::Err {
                ordinal: 3,
                body: json!({ "why": "nope" })
            })
        );
    }

    #[test]
    fn a_packed_fault_settles_as_a_fault() {
        let mut session = packed_session();
        let srv = server_of(&session);
        session
            .set_behavior(&srv, "send", BehaviorKind::Fault, Some(json!({})))
            .unwrap();
        let mut e = Engine::new();
        e.sync(&session);

        let id = e.call(CONN, "send", &json!(["hi"])).unwrap();
        e.run();
        assert_eq!(e.result(id), Some(&CallResult::Fault));
    }

    #[test]
    fn a_reply_that_isnt_the_return_type_faults_under_packed() {
        // `echo` replies with the arguments, not a `Message`.
        let mut session = packed_session();
        let srv = server_of(&session);
        session
            .set_behavior(&srv, "send", BehaviorKind::Echo, Some(json!({})))
            .unwrap();
        let mut e = Engine::new();
        e.sync(&session);

        let id = e.call(CONN, "send", &json!(["hi"])).unwrap();
        e.run();
        assert_eq!(e.result(id), Some(&CallResult::Fault));
        let note = payload_frames(&e, CONN)[1].note.clone().unwrap();
        assert!(note.contains("comline.packed@1"), "{note}");
    }

    #[test]
    fn arguments_that_dont_fit_the_function_are_refused_at_the_call() {
        let mut e = Engine::new();
        e.sync(&packed_session());
        assert!(matches!(
            e.call(CONN, "send", &json!([42])).unwrap_err(),
            RuntimeError::Encode { .. }
        ));
    }

    #[test]
    fn json_rpc_with_packed_is_refused() {
        let mut session = chat::session();
        session.set_transport(chat::CONN, EnvelopeChoice::Jsonrpc, Codec::Packed);
        let mut e = Engine::new();
        e.sync(&session);
        assert_eq!(
            e.connection_error(chat::CONN),
            Some("the jsonrpc@1 envelope requires the json codec")
        );
    }

    /// A `comline.handshake@2` `Hello` for the `chat` package, hex: protocol 0 at line
    /// 0.1.0 with `shape`, and each of `functions` as its number and what that stands for.
    fn chat_hello(shape: u8, functions: &[(u16, u8)]) -> String {
        use comline_runtime::handshake::v2::{
            FunctionEntry, Hash128, Identity, PackageVersion, Protocol, Release, WireEntry,
            WireKind,
        };
        let hello = Hello {
            exchange: Exchange::Offer,
            package_id: Hash128([7; 16]),
            version: PackageVersion::release(0, 1, 0),
            wire: vec![
                WireEntry {
                    kind: WireKind::Format,
                    param_hash: Hash128([1; 16]),
                },
                WireEntry {
                    kind: WireKind::Envelope,
                    param_hash: Hash128([2; 16]),
                },
                WireEntry {
                    kind: WireKind::Handshake,
                    param_hash: Hash128([3; 16]),
                },
            ],
            protocols: vec![Protocol {
                number: 0,
                identity: Identity([4; 4]),
                line: Release::new(0, 1, 0),
                shape_hash: Hash128([shape; 16]),
                functions: functions
                    .iter()
                    .map(|&(number, identity)| FunctionEntry {
                        number,
                        identity: Identity([identity; 4]),
                    })
                    .collect(),
                additions: vec![],
            }],
        };
        Message::Hello(hello)
            .to_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// The `chat` session on `comline.call@3` and `comline.handshake@2`, `send` at wire
    /// number 5 (not its position), both ends sending `hello`.
    fn handshake2_session(params: &[(&str, &str)], hello: &str) -> Session {
        let mut session = chat::session();
        let mut shape = session.shape.clone();
        let proto = &mut shape.schemas[0].protocols[0];
        proto.envelope = ShapeEnvelope::Call3;
        proto.number = Some(0);
        proto.functions[0].call = Some(5);
        shape.connection = Some(crate::shape::ConnectionShape {
            envelope: "comline.call@3".into(),
            handshake: "comline.handshake@2".into(),
            params: params
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            hello: Some(hello.to_string()),
        });
        session.rebuild(shape);
        let ids: Vec<String> = session.instances.iter().map(|i| i.id.clone()).collect();
        for id in ids {
            session.resync_instance(&id);
        }
        session
    }

    #[test]
    fn handshake2_on_call3_handshakes_through_the_runtime_and_calls_by_number() {
        let session = handshake2_session(&[], &chat_hello(9, &[(5, 1)]));
        let mut e = Engine::new();
        e.sync(&session);
        assert_eq!(e.connection_error(CONN), None);
        let id = e.call(CONN, "send", &json!(["hi"])).unwrap();
        e.run();
        assert_eq!(e.result(id), Some(&CallResult::Ok(hello())));

        let frames = &e.tap(CONN).unwrap().frames;
        let handshakes: Vec<&[u8]> = frames
            .iter()
            .filter(|f| f.kind == FrameKind::Handshake)
            .map(|f| f.bytes.as_slice())
            .collect();
        assert_eq!(handshakes.len(), 3, "hello, answer, verdict under `offer`");
        for bytes in &handshakes {
            assert!(bytes.starts_with(&[0x43, 0x4f, 2]), "{bytes:?}");
        }
        let request = frames
            .iter()
            .find(|f| f.kind == FrameKind::Request)
            .unwrap();
        assert_eq!(
            &request.bytes[..3],
            &[0, 0, 5],
            "kind, protocol 0, function 5"
        );
    }

    #[test]
    fn handshake2_symmetric_sends_two_hellos_and_two_verdicts() {
        let session = handshake2_session(&[("exchange", "symmetric")], &chat_hello(9, &[(5, 1)]));
        let mut e = Engine::new();
        e.sync(&session);
        assert_eq!(e.connection_error(CONN), None);
        let shaken = e
            .tap(CONN)
            .unwrap()
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Handshake)
            .count();
        assert_eq!(shaken, 4);
    }

    #[test]
    fn a_stale_handshake2_end_is_judged_by_its_rules() {
        // The server was placed before an edit: same version, another shape.
        let mut session = handshake2_session(&[], &chat_hello(9, &[(5, 1)]));
        let server = session
            .instances
            .iter()
            .position(|i| i.role == Role::Server)
            .unwrap();
        session.instances[server].hello = Some(chat_hello(8, &[(5, 1)]));
        let mut e = Engine::new();
        e.sync(&session);
        assert_eq!(
            e.connection_error(CONN),
            Some("handshake: same_version_differs on protocol 0, refused by the server")
        );

        // Under `warn` it connects, and a function the server lacks fails
        // locally (`degrade`), never reaching the wire.
        let mut session = handshake2_session(
            &[("same_version_differs", "warn")],
            &chat_hello(9, &[(5, 1)]),
        );
        session.instances[server].hello = Some(chat_hello(8, &[]));
        let mut e = Engine::new();
        e.sync(&session);
        assert_eq!(e.connection_error(CONN), None);
        assert_eq!(
            e.call(CONN, "send", &json!(["hi"])),
            Err(RuntimeError::Unavailable {
                cause: UnavailableCause::PeerLacks
            })
        );
        assert!(!e
            .tap(CONN)
            .unwrap()
            .frames
            .iter()
            .any(|f| f.kind == FrameKind::Request));
    }

    #[test]
    fn a_number_that_stands_for_another_function_is_never_called() {
        // Both ends have a function 5, but the server's is another one.
        let mut session = handshake2_session(
            &[("same_version_differs", "warn")],
            &chat_hello(9, &[(5, 1)]),
        );
        let server = session
            .instances
            .iter()
            .position(|i| i.role == Role::Server)
            .unwrap();
        session.instances[server].hello = Some(chat_hello(8, &[(5, 2)]));
        let mut e = Engine::new();
        e.sync(&session);
        assert_eq!(e.connection_error(CONN), None);
        assert_eq!(
            e.call(CONN, "send", &json!(["hi"])),
            Err(RuntimeError::Unavailable {
                cause: UnavailableCause::PeerLacks
            })
        );
        assert!(!e
            .tap(CONN)
            .unwrap()
            .frames
            .iter()
            .any(|f| f.kind == FrameKind::Request));
    }
}
