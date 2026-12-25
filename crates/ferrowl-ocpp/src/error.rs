//! Layered error types, mirroring `ferrowl-modbus`'s hierarchy.
//!
//! `FramingError` (malformed envelope) -> `WsError` (transport) -> `OcppError` (action/decode/
//! validation) -> top-level [`Error`]. Separately, [`CallError`] is what a handler *returns* to
//! signal a protocol-level rejection that is sent back over the wire as an OCPP-J `CallError`
//! frame -- it is distinct from [`Error`], which tears the connection down.

use crate::ocppj::CallErrorCode;

/// Malformed OCPP-J envelope: not a JSON array, wrong arity, bad message-type id, non-string
/// unique id, etc.
#[derive(Debug, thiserror::Error)]
pub enum FramingError {
    #[error("OCPP-J frame is not a JSON array")]
    NotAnArray,
    #[error("OCPP-J frame has invalid arity: {0} elements")]
    BadArity(usize),
    #[error("OCPP-J frame has unknown message type id: {0}")]
    UnknownMessageType(i64),
    #[error("OCPP-J frame field {field} has the wrong JSON type")]
    BadFieldType { field: &'static str },
    #[error("OCPP-J frame is not valid JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// Transport-level failure: tungstenite error, await timeout, or a closed socket.
#[derive(Debug, thiserror::Error)]
pub enum WsError {
    #[error("websocket error: {0}")]
    Tungstenite(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("timed out waiting for reply")]
    Timeout,
    #[error("connection closed")]
    Closed,
    #[error("subprotocol negotiation failed (expected {expected})")]
    Subprotocol { expected: &'static str },
}

/// Wrapper over `validator::ValidationErrors` so it participates in the error hierarchy.
#[derive(Debug, thiserror::Error)]
#[error("validation failed: {0}")]
pub struct ValidationError(#[from] pub validator::ValidationErrors);

/// TLS material (certificate/key/CA) failed to load, parse, or configure. Covers Security
/// Profiles 2 and 3.
#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("io error reading TLS file {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("no certificates found in {0}")]
    NoCertificates(String),
    #[error("no private key found in {0}")]
    NoPrivateKey(String),
    #[error("verify = \"ca-files\": ca_files must be non-empty")]
    EmptyCaFiles,
    #[error("source = \"ephemeral\" is not a valid client identity")]
    EphemeralClientIdentity,
    #[error("verify = \"root-store\" is client-only, not valid on a server")]
    RootStoreOnServer,
    #[error("client certificate verifier configuration failed: {0}")]
    ClientVerifier(String),
    #[error("failed to generate self-signed certificate: {0}")]
    SelfSignedGen(rcgen::Error),
    #[error("failed to encode generated private key: {0}")]
    SelfSignedKeyEncoding(&'static str),
    #[error("rustls configuration error: {0}")]
    Rustls(#[from] rustls::Error),
}

impl From<ferrowl_util::tls::PolicyError> for TlsError {
    fn from(err: ferrowl_util::tls::PolicyError) -> Self {
        match err {
            ferrowl_util::tls::PolicyError::EmptyCaFiles => TlsError::EmptyCaFiles,
            ferrowl_util::tls::PolicyError::EphemeralClientIdentity => {
                TlsError::EphemeralClientIdentity
            }
            ferrowl_util::tls::PolicyError::RootStoreOnServer => TlsError::RootStoreOnServer,
        }
    }
}

/// `extra_headers` (OC-R-117/OC-R-118) construction failure: a reserved/collided name, or a
/// name/value violating the HTTP token/printable-ASCII grammar.
#[derive(Debug, Clone, thiserror::Error)]
pub enum HeaderError {
    #[error("extra_headers: '{0}' collides with a header the client already controls")]
    Reserved(String),
    #[error("extra_headers: '{0}' is not a valid HTTP header name")]
    InvalidName(String),
    #[error("extra_headers: value for '{0}' contains a byte outside 0x20-0x7E")]
    InvalidValue(String),
}

/// OCPP-semantic failure: unknown action, (de)serialization, or request validation.
#[derive(Debug, thiserror::Error)]
pub enum OcppError {
    #[error("unknown action: {0}")]
    UnknownAction(String),
    #[error("payload (de)serialization failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Validation(#[from] ValidationError),
}

/// Top-level error returned by builders and core loops. A returned `Error` means the operation or
/// connection failed -- contrast with [`CallError`], which is a protocol-level rejection that
/// stays on the wire.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Framing(#[from] FramingError),
    #[error("{0}")]
    Ws(#[from] WsError),
    #[error("{0}")]
    Ocpp(#[from] OcppError),
    #[error("{0}")]
    Tls(#[from] TlsError),
    #[error("{0}")]
    Header(#[from] HeaderError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("operation not supported by this OCPP version")]
    NotSupported,
    #[error("the core task is not running")]
    NotRunning,
    #[error("no connection with id {0}")]
    UnknownConnection(u64),
    #[error("call rejected by peer: {0}")]
    Call(CallError),
    #[error("internal channel closed")]
    ChannelClosed,

    /// The command channel holds its maximum of unsent commands.
    #[error("too many unsent messages")]
    ChannelFull,
    /// OC-R-048 — a connection that completed its WebSocket handshake was subsequently dropped
    /// (peer close, read error, or write failure), as opposed to a failed dial.
    #[error("the connection to the peer was dropped")]
    Disconnected,
}

/// A protocol-level rejection a handler returns; serialized to an OCPP-J `CallError` frame
/// `[4, id, errorCode, errorDescription, details]` and sent back to the peer.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{code:?}: {description}")]
pub struct CallError {
    pub code: CallErrorCode,
    pub description: String,
    pub details: serde_json::Value,
}

impl CallError {
    /// Construct a `CallError` with the given code and description and an empty details object.
    pub fn new(code: CallErrorCode, description: impl Into<String>) -> Self {
        Self {
            code,
            description: description.into(),
            details: serde_json::Value::Object(Default::default()),
        }
    }
}

impl From<OcppError> for CallError {
    fn from(err: OcppError) -> Self {
        let code = match &err {
            OcppError::UnknownAction(_) => CallErrorCode::NotImplemented,
            OcppError::Json(_) => CallErrorCode::FormationViolation,
            OcppError::Validation(_) => CallErrorCode::FormationViolation,
        };
        CallError::new(code, err.to_string())
    }
}
