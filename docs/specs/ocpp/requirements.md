# OCPP — Requirements

Version-generic engine, Charging Station (CS) and CSMS roles, OCPP-J framing over WebSocket, call correlation and timeouts, security profiles, simulated CS/CSMS state machines, OCPP module configuration.

See [`../README.md`](../README.md). Companions: [`api-contract.md`](./api-contract.md) (action tables, config fields), [`data-contract.md`](./data-contract.md) (wire frames, payload shapes, state model), [`edge-cases.md`](./edge-cases.md).

---

## Versions

**OC-R-001** — Exactly three versions: 1.6, 2.0.1, 2.1. Every version reachable in both roles.

**OC-R-002** — Each version declares its complete action table: exactly 28 actions for 1.6, 64 for 2.0.1, 90 for 2.1.

**OC-R-003** — Each version's table partitions into a CS-originated set and a CSMS-originated set: disjoint, together covering every action.

**OC-R-004** — Each version declares exactly one WebSocket subprotocol token: `ocpp1.6`, `ocpp2.0.1`, `ocpp2.1`. Fixed by version, never configurable.

**OC-R-005** — Every CSMS-originated action carries a connector scope `None` (no connector/EVSE field), `Optional` (field may be omitted), or `Required`, derived from the request's top-level connector/EVSE target.

**OC-R-006** — Each action exposes a `Default`-derived request template and response template, retrievable by wire action name. Unknown name → no template, not an error.

**OC-R-007** — 2.1 is a strict superset of 2.0.1: every 2.0.1 action name exists in 2.1; the 26 additional actions are additive.

**OC-R-008** — A version's request-validation rules apply to every inbound Call before it reaches a handler, not to outbound Calls.

---

## OCPP-J framing

**OC-R-009** — Wire format OCPP-J: JSON arrays in WebSocket **text** frames. Exactly three envelopes: Call `[2, uniqueId, action, payload]`, CallResult `[3, uniqueId, payload]`, CallError `[4, uniqueId, errorCode, errorDescription, errorDetails]`.

**OC-R-010** — Decoding rejects a frame that is not valid JSON, not an array, carries an unknown message-type id, has the wrong element count for its type (4 / 3 / 5), or whose `uniqueId`, `action`, or `errorCode` is not a JSON string.

**OC-R-011** — A unique id is an arbitrary string. Every outbound Call generates a fresh UUID v4; an inbound Call's id is echoed back verbatim on the reply.

**OC-R-012** — `errorCode` is one of exactly ten spec-fixed codes ([`api-contract.md`](./api-contract.md)). An unrecognized code on the wire maps to `GenericError`, not a frame failure.

**OC-R-013** — Non-text WebSocket frames (binary, ping, pong) are ignored without error, never treated as OCPP-J.

---

## Connection engine

**OC-R-014** — A connection is full-duplex: both peers may originate Calls concurrently on one socket. The engine is role-agnostic; CS and CSMS share one connection implementation.

**OC-R-015** — Outbound frames serialize through a single writer; frames never interleave on the wire.

**OC-R-016** — Each inbound Call dispatches in its own task; a slow or re-entrant handler never blocks reading further frames.

**OC-R-017** — An outbound Call awaiting a reply is registered in a correlation table keyed by unique id; an inbound CallResult or CallError completes the matching entry.

**OC-R-018** — A CallResult carries no action name; the reply is decoded using the originating action to select the response type.

**OC-R-019** — A CallResult or CallError matching no pending entry is discarded silently, connection undisturbed.

**OC-R-020** — Every awaited outbound Call is bounded by the configured reply timeout. On expiry the entry is discarded and the caller receives a `GenericError` rejection.

**OC-R-021** — A Call may be sent fire-and-forget: no correlation entry, no reply delivered.

**OC-R-022** — On teardown every still-pending outbound Call fails with a `GenericError` rejection; no caller left waiting.

**OC-R-023** — A peer's WebSocket close, or a transport error while reading, ends the connection: the role's command loop is signalled, the connection torn down, the role's disconnect hook fires.

**OC-R-024** — A malformed inbound frame is logged and does not tear down the connection; it is skipped except where OC-R-098 requires a CallError.

**OC-R-121** — Teardown does not block on an in-flight inbound Call handler: `shutdown()` aborts every running handler. An aborted handler never sends its reply.

---

## Errors

**OC-R-025** — A handler can reject an inbound Call at protocol level by returning a call error (code, description, details), sent as a CallError frame, connection intact.

**OC-R-026** — An inbound Call naming an action the negotiated version lacks → CallError `NotImplemented`.

**OC-R-027** — An inbound Call whose payload fails to deserialize into the action's request type, or fails the version's validation rules → CallError `FormationViolation`.

**OC-R-028** — A CallError received in reply to an outbound Call surfaces to the caller as a rejection carrying the peer's code, description, details verbatim, never a connection failure.

**OC-R-098** — A frame that fails to decode but is identifiable as a Call (`messageTypeId` 2) with a string `uniqueId` is answered with CallError `FormationViolation` carrying that id.

**OC-R-099** — A frame whose id cannot be recovered (not JSON, not an array, no `messageTypeId` of 2, or non-string `uniqueId`) is logged and skipped, no reply.

**OC-R-100** — A malformed CallResult or CallError is never answered, id recoverable or not.

---

## Security — transport

### Security profiles and Basic Auth

**OC-R-029** — Three security profiles: Profile 1 (HTTP Basic Auth over plain `ws://`), Profile 2 (TLS, server certificate only), Profile 3 (mutual TLS).

**OC-R-030** — A CS with Basic Auth configured sends `Authorization: Basic <base64(user:pass)>` on the WebSocket upgrade request.

**OC-R-031** — A CSMS with Basic Auth configured rejects any upgrade whose `Authorization` header is absent or mismatched, answering HTTP 401, never disclosing the expected credential.

**OC-R-032** — A CSMS rejects an upgrade not advertising the version's subprotocol token, answering HTTP 400. On acceptance it echoes the token in `Sec-WebSocket-Protocol`.

**OC-R-033** — A Basic Auth password never appears in a log line, including via debug formatting.

### CS TLS client policy

**OC-R-034** — A CS's trust anchors are exactly those its `verification` names: `CertVerification::RootStore` = webpki root store plus every `extra_ca_files` entry; `CertVerification::CaFiles` = exactly the named `ca_files`; `CertVerification::Skip` = no anchor (OC-R-036).

**OC-R-035** — A CS presents a client certificate when, and only when, its policy is `ClientTlsPolicy::Mutual`; `Tls` and `None` present none.

**OC-R-166** — A CS presenting a client certificate (OC-R-035) with `CertSource::Files` presents the PEM pair at `cert_file`/`key_file`.

**OC-R-167** — A CS presenting a client certificate (OC-R-035) with `CertSource::SelfSigned` presents OC-R-115's cached ephemeral pair.

**OC-R-168** — `CertSource::Ephemeral` as a CS client identity (OC-R-035) is rejected at construction (MB-R-176).

**OC-R-036** — A CS with `CertVerification::Skip` accepts any server certificate without authenticating it (signature check performed, chain/identity check skipped).

**OC-R-129** — A CS with `CertVerification::RootStore` verifies the server certificate against the native root store plus every `extra_ca_files` entry.

**OC-R-130** — A CS with `CertVerification::CaFiles` verifies the server certificate against exactly the named `ca_files`, not the native store; `ca_files` non-empty.

### CSMS TLS identity and mutual TLS

**OC-R-037** — A CSMS TLS server certificate comes from the PEM files of `CertSource::Files` or an ephemeral self-signed certificate (`SelfSigned` or `Ephemeral`).

**OC-R-131** — A CSMS's self-signed pair (OC-R-037) is generated once and cached for the module instance's life, reused across every bind, reconnect-driven rebind, `:restart`/`:reload`, and config edit leaving the identity self-signed.

**OC-R-169** — A torn-down and freshly constructed CSMS instance discards the cached self-signed pair (OC-R-131) and generates a new one.

**OC-R-170** — A CSMS's cached self-signed pair (OC-R-131) is never written to disk.

**OC-R-132** — A CSMS's cached self-signed pair (OC-R-131) is regenerated only when the identity changes to `SelfSigned`/`Ephemeral` from `Files`, or the TLS mode transitions from `None` to `Tls`/`Mutual` while the identity is already self-signed.

**OC-R-038** — A generated self-signed CSMS certificate carries the listener's configured host as a subject-alternative name, plus `localhost` when the host differs.

**OC-R-039** — With a CSMS's `ServerTlsPolicy::Mutual`, client-certificate verification is governed by `verification`. `CaFiles`: a client presenting no certificate, or one not signed by any configured `ca_files`, is rejected; any one CA suffices; `ca_files` non-empty, construction failing otherwise.

**OC-R-133** — With a CSMS's `ServerTlsPolicy::Mutual` (OC-R-039), `CertVerification::RootStore` is rejected at construction as client-only.

**OC-R-134** — With a CSMS's `ServerTlsPolicy::Mutual` (OC-R-039), `CertVerification::Skip` still rejects a client presenting no certificate, but a presented one is accepted without CA validation (signature check performed, chain/identity skipped).

**OC-R-040** — `ServerTlsPolicy::Mutual` with a self-signed CSMS certificate (`identity: CertSource::SelfSigned`) is permitted with either `verification` mode, `CaFiles` (≥1 file) or `Skip`. `CaFiles` with zero files remains rejected at construction (OC-R-039).

**OC-R-041** — Failing to open, parse, or find a certificate or private key in a configured PEM file fails the CS connection start or CSMS listener start with a TLS error, before any socket work.

### Endpoint scheme and TLS material

**OC-R-042** — The endpoint scheme is authoritative for a server's transport: `wss://` binds a TLS-terminated listener; `ws://` binds plain TCP even when a `ServerTlsPolicy` other than `None` is configured, the whole policy inert.

**OC-R-097** — The scheme is authoritative for a client's transport the same way: a `ws://` CS endpoint connects in plaintext and ignores any TLS material.

**OC-R-095** — A `wss://` **server** endpoint whose `identity` is `CertSource::Ephemeral` binds with an ephemeral self-signed certificate and reports the fallback in the module log.

**OC-R-171** — A `wss://` server endpoint whose `identity` is `CertSource::SelfSigned` binds with a self-signed certificate as OC-R-095 does, without logging a fallback.

**OC-R-172** — A `wss://` server endpoint (OC-R-095) never silently binds plain TCP.

**OC-R-096** — A `wss://` server's TLS material follows its `identity`: `SelfSigned` presents an ephemeral self-signed certificate; `Files` presents the named certificate + key; `Ephemeral` presents OC-R-095's logged fallback. Self-signed pair cadence per OC-R-037.

**OC-R-112** — A half-configured certificate pair is not representable in a config file: `CertSource::Files` carries `cert_file` and `key_file` as required fields, so naming one without the other fails to deserialize. The rule survives only in the dialog, whose inputs are independently editable: error border on a blank cert/key input while shown; refuses to close on submit while either of a role's pair is blank, CSMS identity and CS mTLS identity alike (MB-R-171).

**OC-R-115** — Under `ClientTlsPolicy::Mutual` with `identity: CertSource::SelfSigned`, a CS presents an ephemeral self-signed certificate/key pair as its mTLS identity, generated and cached per OC-R-037, never written to disk.

### Security config shape

**OC-R-126** — The OCPP device security config carries its TLS material as a `tls` sub-block holding one `ServerTlsPolicy` under `server` and one `ClientTlsPolicy` under `client`, serialized `[security.tls.server]`/`[security.tls.client]`.

**OC-R-156** — `username` and `password` remain flat members of `security` (OC-R-126), shared by both roles.

**OC-R-157** — Each policy in the `tls` sub-block (OC-R-126) independently defaults to `None`, so an absent `[security.tls]` block is exactly both policies `None`.

**OC-R-158** — A CS or CSMS decides whether TLS is configured by matching its own role's policy variant in the `tls` sub-block (OC-R-126); the other role's policy is inert, never validated against this role's rules.

**OC-R-159** — The endpoint scheme remains authoritative over the `tls` sub-block's policy (OC-R-126, OC-R-042).

### Extra upgrade headers and connection log lines

**OC-R-117** — A CS device config may declare `extra_headers`, an ordered list of `HeaderDef { name, value }`.

**OC-R-152** — Every configured `extra_headers` header (OC-R-117) is sent on the WebSocket upgrade in addition to any header the client sets itself (OC-R-030's `Authorization`, OC-R-004's subprotocol token).

**OC-R-153** — Construction rejects an `extra_headers` `HeaderDef` (OC-R-117) whose `name` case-insensitively matches a client-controlled header (`Authorization`, `Host`, `Upgrade`, `Connection`, `Sec-WebSocket-Key`, `Sec-WebSocket-Version`, `Sec-WebSocket-Protocol`, `Sec-WebSocket-Extensions`), naming it in the error.

**OC-R-118** — `HeaderDef.name` matches the HTTP token grammar (visible ASCII, no separators or whitespace); `HeaderDef.value` contains only printable ASCII (0x20–0x7E), excluding CR/LF and other controls. Construction rejects any violation, naming the offending header and field.

**OC-R-119** — `extra_headers` is a client-only device config field, not exposed through the `--ocpp` key=value CLI form, consistent with the other list-shaped client-only fields (`connectors`, `config`).

**OC-R-120** — Every line the OCPP crate passes to a CS module's log callback — connection status lines (e.g. "Client disconnected") and diagnostic lines alike — goes to the module log at its level (OC-R-180), never the message log, which records only request/response pairs (data-contract.md `## Message log`).

**OC-R-182** — A CS appends a line to its module's log each time its WebSocket connection to the CSMS is established, at Info (OC-R-180).

**OC-R-183** — A CS's line reporting a failed dial (TCP connect, TLS handshake, WebSocket upgrade) carries Error (OC-R-180), whether or not `reconnect` retries it.

**OC-R-184** — A CS's line reporting that an established connection dropped other than by `:stop` or terminate carries Warning (OC-R-180).

**OC-R-185** — A CS's line reporting a disconnect caused by `:stop`, `:restart` or terminate carries Info (OC-R-180).

**OC-R-186** — A CS's line announcing a reconnect backoff wait or a reconnect attempt carries Info (OC-R-180).

---

## Security — setup dialog

### Setup dialog — server role

**OC-R-110** — The OCPP setup dialog offers a server-role Self-Signed toggle, shown whenever the TLS selector (OC-R-127) is TLS or mTLS.

**OC-R-143** — With the server-role Self-Signed toggle (OC-R-110) On, the server `cert_file`/`key_file` inputs are hidden and the resolved identity is `CertSource::SelfSigned` regardless of text; validation does not require those files. The toggle has no effect on the client-CA list or the selector's mTLS position.

**OC-R-144** — The server-role Self-Signed toggle (OC-R-110) leaves the hidden `cert_file`/`key_file` inputs' stored text unmodified, so Off restores the paths and re-requires them.

**OC-R-150** — Server role: mTLS with a non-empty shared CA list (OC-R-113) and Skip Verify Off → `ServerTlsPolicy::Mutual` with `CertVerification::CaFiles` holding exactly those files; an empty list there is a validation error.

**OC-R-151** — The dialog also offers a server-role Skip Verify toggle, shown whenever mTLS is selected: On hides the client-CA list (OC-R-113) and resolves verification to `CertVerification::Skip` regardless of entries, list preserved for Off.

### Setup dialog — shared CA list

**OC-R-113** — The dialog presents CA file paths through one shared list widget (server (CSMS) role: client-CA list, shown whenever mTLS is selected; client (CS) role: server-CA list, OC-R-125), mirroring MB-R-136: zero or more paths added, edited, or removed individually.

**OC-R-149** — An add-entry confirm on the shared CA list widget (OC-R-113) is rejected (sub-dialog stays open with an inline error, nothing appended) unless the path is non-empty, exists on disk at the base directory NF-R-073 names, is not a directory, and has extension `pem`/`crt`/`key` (case-insensitive).

### Setup dialog — client role

**OC-R-111** — The dialog's client-side Root Store toggle and server-CA list (OC-R-125) are both hidden whenever Skip-Verify is On. The client-role Skip-Verify toggle itself is shown only when the TLS selector (OC-R-127) is TLS or mTLS, since a connection with TLS off has no certificate to verify.

**OC-R-145** — With the client-role Skip-Verify toggle (OC-R-111) On, the resolved verification is `CertVerification::Skip`.

**OC-R-146** — The client-role Skip-Verify toggle (OC-R-111) leaves the hidden Root Store toggle's and server-CA list's stored state unmodified, so Off restores what was entered.

**OC-R-116** — The dialog offers a CS (client) role Self Signed toggle, shown whenever mTLS is selected.

**OC-R-147** — With the CS (client) role Self Signed toggle (OC-R-116) On, the Client Cert/Key inputs are hidden and excluded from the resolved config regardless of text, resolving to `ClientTlsPolicy::Mutual` with `identity: CertSource::SelfSigned`; validation does not require those files.

**OC-R-148** — The CS (client) role Self Signed toggle (OC-R-116) leaves the hidden Client Cert/Key inputs' stored text unmodified, so Off restores and re-requires the paths.

**OC-R-125** — The dialog's client (CS) role offers, whenever Skip-Verify is Off and the TLS selector (OC-R-127) is TLS or mTLS, a Root Store toggle (default On) plus the shared CA list widget (OC-R-113) holding zero or more server-CA paths, replacing the single `ca_file` input.

**OC-R-173** — With the client-role Root Store toggle On (OC-R-125), the config resolves to `CertVerification::RootStore` with the CA list as `extra_ca_files`, empty or not.

**OC-R-174** — With the client-role Root Store toggle Off (OC-R-125), the config resolves to `CertVerification::CaFiles` with the CA list as `ca_files`.

**OC-R-154** — With the client-role Root Store toggle (OC-R-125) Off, an empty shared CA list is a validation error refusing to close the dialog (OC-R-150).

**OC-R-155** — Skip-Verify On hides both the client-role Root Store toggle and the shared CA list (OC-R-125) per OC-R-111.

**OC-R-228** — The setup dialog's client role offers an `Auto Boot` toggle with `On` and `Off` for the automatic boot (OC-R-227), hidden for the server role.

### Setup dialog — TLS selector and Basic Auth

**OC-R-127** — The dialog presents TLS through a single three-way selector, Off / TLS / mTLS, shown for both roles and applying to the instance's own role, with no "security level" or profile selection. The selector maps one-to-one onto the role's policy variant (Off → `None`, TLS → `Tls`, mTLS → `Mutual`), each variant contributing exactly its payload (OC-R-110, OC-R-111, OC-R-113, OC-R-116, OC-R-125).

**OC-R-160** — The TLS selector's (OC-R-127) Off position never resolves to a `Tls` variant with placeholder identity or verification, so a dialog-created station with TLS off carries the same `None` policy a file-created one does.

**OC-R-161** — The dialog's Protocol field is a read-only display derived from the TLS selector (OC-R-127) alone (`wss://` whenever the selector is other than Off, `ws://` at Off), and the resolved endpoint carries the scheme displayed, so the dialog can never produce the scheme/policy mismatch OC-R-042 and OC-R-097 render inert.

**OC-R-162** — The dialog carries no explanatory row beneath the Protocol display (OC-R-161).

**OC-R-163** — Changing the TLS selector (OC-R-127) leaves every hidden widget's stored state unmodified, so returning to a previous selection restores what was entered (MB-R-186).

**OC-R-128** — The dialog offers Basic Authentication as an On/Off selection independent of the TLS selector, shown for both roles, with username and password inputs on one line shown only while On.

**OC-R-164** — With Basic Authentication (OC-R-128) On and both inputs non-empty, `username`/`password` are set in `security`; Off → both unset regardless of text, stored text left unmodified.

**OC-R-165** — Basic Authentication (OC-R-128) On with TLS Off is valid (Profile 1, OC-R-029), as is On with TLS or mTLS.

---

## Role — Charging Station (CS, client)

**OC-R-043** — A CS dials a full WebSocket URL (scheme, host, port, path), advertising exactly its version's subprotocol token.

**OC-R-044** — The charge-point identity is the last non-empty path segment of the URL.

**OC-R-045** — A CS accepts commands on a command channel while connected: send a Call and await its typed reply, send without awaiting, terminate.

**OC-R-046** — A CS answers CSMS-originated Calls through a handler and exposes connect and disconnect lifecycle hooks.

**OC-R-047** — Terminating a CS, or closing its command channel, tears the connection down and ends the client task successfully.

**OC-R-048** — With `reconnect` enabled (default), a CS never ends its task on a failed dial or dropped connection; it waits a backoff and retries per MB-R-051.

**OC-R-135** — With `reconnect` disabled, a CS's failed dial or dropped connection ends the task with that error, after emitting a disconnected status.

**OC-R-105** — A CS's backoff resets to 1 s after any connection whose WebSocket handshake completed, regardless of whether any OCPP message was exchanged.

**OC-R-106** — Terminating a CS, or closing its command channel, while backing off aborts the wait immediately and ends the task with success (extends OC-R-047).

**OC-R-107** — `reconnect`, the endpoint, and the security (TLS/auth) configuration are re-read from the shared device config on every dial attempt, so an edit takes effect on the next reconnect without restart (MB-R-056).

**OC-R-114** — With `reconnect` enabled, a CS logs the failure reason for each failed dial or dropped connection, and the wait duration before each backoff wait (MB-R-051).

**OC-R-123** — A CS module's displayed status follows MB-R-137's three-state rule: `CONNECTED` while the WebSocket is open; `RECONNECTING` while the task runs but is not connected (OC-R-048); `DISCONNECTED` while the task is not running.

**OC-R-175** — A terminate, or the command channel closing, arriving while a CS dial attempt is in flight (TCP connect, TLS handshake, or WebSocket handshake) aborts that attempt immediately and ends the client task with success, without waiting for the attempt to succeed or fail (OC-R-106 covers the same arrival during a backoff wait; OC-R-047 the connected case).

---

## Role — CSMS (server)

### Listener and commands

**OC-R-049** — A CSMS binds a TCP listener on a configured host and port and accepts CS connections in a loop, serving each concurrently. Port `0` binds an OS-assigned port; the bound address is retrievable.

**OC-R-050** — When TLS is configured, every accepted socket is TLS-terminated before the WebSocket handshake.

**OC-R-051** — Each accepted connection gets an opaque, monotonically increasing connection id from 1. The charge-point identity from the URL path is kept as metadata against that id, **not** used as the connection key, so reconnects and duplicate identities never collide.

**OC-R-052** — A CSMS accepts commands: send a Call to one connection with or without awaiting, broadcast a fire-and-forget Call to every live connection, disconnect one connection, terminate.

**OC-R-053** — Terminating a CSMS terminates every live connection and ends the accept loop.

**OC-R-108** — A CSMS's listener-bind backoff resets to 1 s once the listener has bound and accepted at least one connection.

**OC-R-109** — Terminating a CSMS while backing off from a failed bind aborts the wait immediately and ends the module task successfully (extends OC-R-053).

**OC-R-178** — Every failed listener-bind attempt of a CSMS appends an Error-level line to that module's module log (its tab log, UI-R-043), never its message log, naming the configured host and port and the OS error, whether or not `reconnect` retries it (OC-R-139).

**OC-R-054** — A connection is deregistered when its loop ends, for any reason.

**OC-R-055** — A command addressing an unknown connection id fails that command alone: awaited Call → `InternalError` rejection; fire-and-forget → logged and dropped. Server keeps running.

**OC-R-056** — A CSMS answers CS-originated Calls through a handler told which connection the Call arrived on.

**OC-R-176** — A terminate, or the command channel closing, arriving while a CSMS listener bind is in flight aborts the bind immediately and ends the server task with success, without waiting for it to complete.

**OC-R-177** — A terminate, or the command channel closing, arriving while a CSMS `accept()` is pending aborts it immediately and ends the server task with success, without waiting for a connection to arrive.

**OC-R-179** — A CSMS listener binds its host and port exclusively: a bind on a host and port another socket already holds bound fails with address-in-use, never sharing the port with that socket.

### CSMS log lines

**OC-R-181** — Every line the OCPP crate passes to a CSMS module's log callback is appended to that module's tab log at its level (OC-R-180), none dropped.

**OC-R-187** — A CSMS appends a line naming the bound host and port to its module's log each time its listener binds, at Info (OC-R-180).

**OC-R-188** — A CSMS's line reporting an `accept()` error (OC-E-033) carries Warning (OC-R-180).

**OC-R-189** — A CSMS's line reporting a TLS handshake failure on an accepted socket (OC-E-038) carries Error (OC-R-180), matching MB-R-178.

**OC-R-190** — A CSMS appends a line naming the station identity to its module's log each time a station's connection is registered or deregistered, at Info (OC-R-180).

**OC-R-191** — The line reporting a parked command dropped because the in-flight CS dial or CSMS bind failed (OC-E-097) carries Warning (OC-R-180).

**OC-R-195** — A CSMS's line reporting a failed WebSocket upgrade handshake from an accepted peer carries Error (OC-R-180), matching OC-R-189.

**OC-R-196** — A CSMS's line reporting a command addressed to a station connection that does not exist carries Warning (OC-R-180).

**OC-R-197** — After each `accept()` error (OC-E-033), a CSMS waits a fixed 1 s, not configurable, before accepting again, live station connections being served throughout the wait.

---

## Simulated Charging Station behavior

### State and automatic sending

**OC-R-057** — A CS module maintains charge-point-wide state (model, vendor, firmware version, serial number, configuration/variable key store, CSMS-supplied heartbeat cadence, charge-point-level reservation) and a list of connector states, multiplexed over the single WebSocket.

**OC-R-058** — Each connector carries its own metering, status, transaction, per-purpose charging limits, RFID tag, reservation.

**OC-R-254** — The limit field of a purpose shows, on each connector, the limit of the valid profile (OC-R-252, OC-R-253) with the highest stack level among the profiles of that purpose that apply to the connector, and is empty when there is none. The fields and their purposes are listed in the data contract under `### Connector level`.

**OC-R-257** — Of two valid profiles with the same purpose and stack level, the one installed for the connector or its EVSE wins over the one installed for connector or EVSE 0 (OC-R-254, OC-R-255).

**OC-R-258** — Each connector of the client view has a read-only field `Effective Charge Limit` that shows the lowest of the connector's limits (OC-R-254) with its unit, with or without a running transaction, and is empty when there is none.

**OC-R-259** — While a connector has a valid `TxProfile`, its default limit does not count for `Effective Charge Limit` (OC-R-258).

**OC-R-260** — `Effective Charge Limit` (OC-R-258) compares a limit in A with a limit in W through the conversion in OC-R-267, and shows the lowest one in its own unit.

**OC-R-267** — A limit in W equals the limit in A times the connector's `Voltage`, read as the voltage of one phase, times the number of phases in its `Used Phases`.

**OC-R-262** — The limit fields `Charge Limit`, `Default Charge Limit`, `Max Charge Limit` and, in 2.x only, `External Charge Limit` of the client view are read-only for the operator and for Lua scripts, which access them through `Get` and `Set` of the `C_OCPP` API (SC-R-085).

**OC-R-059** — A defined subset of CS-originated actions is *state-driven*: request built entirely from observed state, sent without a dialog. All others send through a dialog.

**OC-R-060** — While connected, and unless held back (OC-R-220), the CS sends Heartbeat automatically at the cadence the CSMS returned in its latest `Accepted` BootNotification response, falling back to 30 s when absent or zero, never faster than 1 s.

**OC-R-061** — While connected, and unless held back (OC-R-220), the CS sends MeterValues automatically about every 5 s per connector with a live transaction; none when no transaction is live.

**OC-R-062** — Losing the connection halts all automatic transmission and resets the heartbeat cadence counter.

**OC-R-221** — With the automatic boot on (OC-R-227), the CS, which is the charging station a client simulates, sends one `BootNotification` after each successful connection, reconnects included, in 1.6, 2.0.1 and 2.1.

**OC-R-222** — With the automatic boot on (OC-R-227), a `BootNotification` answer of `Pending` or `Rejected` makes the CS send the next `BootNotification` after the interval the answer carries, or after 30 s when that interval is absent or 0.

**OC-R-223** — While the registration status (OC-R-225) is `Accepted`, the CS sends no further automatic `BootNotification` on that connection.

**OC-R-224** — With the automatic boot on (OC-R-227), a `BootNotification` answer of `Accepted` makes the CS send one `StatusNotification` per connector with that connector's current status.

**OC-R-225** — The CS's registration status is the status of the latest `BootNotification` answer on the current connection, whether the CS, an operator or a script sent the request.

**OC-R-229** — The CS's registration status (OC-R-225) is `None` while the client is disconnected or the current connection has no `BootNotification` answer yet.

**OC-R-226** — The client view shows the registration status (OC-R-225) at charge-point level under the label `Registration Status`, which is also the field name for `C_OCPP` `Get` (SC-R-085).

**OC-R-220** — With the automatic boot on (OC-R-227), the CS holds back automatic Heartbeat and MeterValues while the registration status (OC-R-225) is not `Accepted`.

**OC-R-198** — In 2.0.1 and 2.1, each connector carries a charging state, one of `Charging`, `EVConnected`, `SuspendedEV`, `SuspendedEVSE`, `Idle`, which the operator sets like the connector's status.

**OC-R-199** — A new 2.x connector's charging state is `Idle`.

**OC-R-200** — Setting a connector's charging state (OC-R-198) changes neither its status nor its metering values.

**OC-R-201** — Setting a connector's charging state (OC-R-198) transmits no message by itself.

**OC-R-202** — Writing the device config never stores a 2.x connector's charging state (OC-R-198).

### Inbound Call handling

**OC-R-063** — An inbound Call carrying a top-level connector/EVSE id the station lacks → CallError `PropertyConstraintViolation`. Id `0` and an absent id are always valid (the charge point itself).

**OC-R-064** — An inbound Call the CS simulator does not model is default-accepted with the action's `Default`-derived response.

**OC-R-065** — The CS answers configuration reads from its key store: a request naming keys returns the known ones and lists the unknown; a request naming none returns every key.

**OC-R-066** — A configuration write updates an existing writable key, is rejected for a read-only key, and creates a missing key.

**OC-R-067** — An inbound charging-profile installation is rejected when its stack level exceeds the configured maximum stack level. Absent that configuration key, no ceiling.

**OC-R-068** — Clearing charging profiles removes exactly the stored profiles (OC-R-250) that match every criterion the request gives: ID, target, purpose and stack level.

**OC-R-250** — The CS stores each accepted charging profile that carries a limit with its ID, purpose, stack level, target, start (`startSchedule`, or the time of receipt when that is absent), schedule duration, validity period, limit and rate unit.

**OC-R-251** — An accepted charging profile that carries a limit replaces every stored profile (OC-R-250) that has the same ID, or the same purpose, stack level and target.

**OC-R-252** — A stored charging profile (OC-R-250) is valid from its start until its duration ends, or without an end when it has no duration.

**OC-R-253** — A stored charging profile is not valid before its `validFrom` or from its `validTo` on, where given, even if OC-R-252 makes it valid.

**OC-R-255** — A charging profile installed for connector or EVSE 0 applies to every connector.

**OC-R-256** — A charging profile installed for a 2.x EVSE other than 0 applies to every connector of that EVSE.

**OC-R-261** — The CS answers `Rejected` to a `TxProfile` whose target has no running transaction, whose transaction ID differs from the running one, or whose target is connector or EVSE 0.

**OC-R-264** — The CS answers `ClearChargingProfile` with `Accepted` when it removed at least one profile (OC-R-068), and with `Unknown` when no stored profile matched.

**OC-R-263** — The CS keeps its stored charging profiles (OC-R-250) when the connection is lost, on a reset (OC-R-071) apart from the profiles OC-R-072 removes, and when the module is reconfigured in place (OC-R-085).

**OC-R-268** — The CS discards its stored charging profiles (OC-R-250) when the module is stopped, restarted (OC-R-084) or closed.

**OC-R-069** — A reservation is recorded at the level the request targets (charge point or connector) and cleared by a cancellation carrying the same reservation id, at whichever level holds it.

**OC-R-242** — A `TriggerMessage` for `BootNotification`, `Heartbeat`, `MeterValues` or `StatusNotification` is answered `Accepted`.

**OC-R-230** — After answering a `TriggerMessage` for `BootNotification`, `Heartbeat`, `MeterValues` or `StatusNotification` with `Accepted` (OC-R-242), the CS transmits the requested message.

**OC-R-231** — A `TriggerMessage` for `MeterValues`, `StatusNotification` or `TransactionEvent` that names a connector covers only that connector.

**OC-R-244** — A 2.x `TriggerMessage` for `MeterValues`, `StatusNotification` or `TransactionEvent` that names an EVSE but no connector covers every connector of that EVSE.

**OC-R-232** — A `TriggerMessage` for `MeterValues`, `StatusNotification` or `TransactionEvent` that names no connector or EVSE covers every connector.

**OC-R-245** — The CS transmits one `MeterValues` or `StatusNotification` per connector that the `TriggerMessage` covers.

**OC-R-238** — The CS transmits the messages of one `TriggerMessage` one at a time, in the order the client view lists the connectors.

**OC-R-233** — The CS transmits triggered `MeterValues` (OC-R-230) whether or not the connector has a live transaction, unlike the automatic ones (OC-R-061).

**OC-R-239** — Every meter sample the CS transmits because of a `TriggerMessage` carries the reading context `Trigger`.

**OC-R-241** — A 2.x `BootNotification` sent under OC-R-230 carries the reason `Triggered`.

**OC-R-243** — A 2.x `TriggerMessage` for `TransactionEvent` that covers a live transaction is answered `Accepted`.

**OC-R-234** — After answering a 2.x `TriggerMessage` for `TransactionEvent` with `Accepted` (OC-R-243), the CS transmits one `TransactionEvent` with `eventType=Updated` per live transaction covered.

**OC-R-235** — A `TransactionEvent` sent under OC-R-234 carries the trigger reason `Trigger`.

**OC-R-240** — A `TransactionEvent` sent under OC-R-234 carries the current meter samples of the connector that holds the transaction.

**OC-R-236** — A 2.x `TriggerMessage` for `TransactionEvent` that covers no live transaction is answered `Rejected`.

**OC-R-237** — A `TriggerMessage` for any message not named in OC-R-230 or OC-R-234 is answered `NotImplemented`.

### Transactions

**OC-R-070** — A remotely started transaction mints a local transaction id, puts the targeted connector (absent an explicit target, the first) into the in-use status OC-R-122 names, and transmits the transaction-start message (`StartTransaction` for 1.6, `TransactionEvent` with `eventType=Started` for 2.0.1/2.1) through the same send path the RFID/operator flow uses, so the CSMS learns the id via the normal wire message.

**OC-R-136** — A remote stop clears the transaction (OC-R-070) and returns the connector to available.

**OC-R-071** — A reset returns every connector to available, clears its transaction, zeroes its session energy, limited to the named EVSE's connectors when a 2.x reset names an EVSE other than `0`.

**OC-R-122** — Whenever a transaction-start message (`StartTransaction` or `TransactionEvent` `eventType=Started`) is transmitted, by RFID/operator action or accepted remote-start (OC-R-070), the same send also transmits a `StatusNotification` for that connector with its updated status: `ChargePointStatus::Charging` for 1.6, `ConnectorStatusEnumType::Occupied` for 2.0.1/2.1.

**OC-R-072** — Ending a transaction removes only the `TxProfile` profiles of that transaction. All other stored charging profiles persist.

**OC-R-203** — Every `TransactionEvent` the 2.x client builds from connector state carries `transactionInfo.chargingState` set to that connector's current charging state (OC-R-198).

**OC-R-204** — Starting a 2.x transaction, by RFID, operator action or accepted remote start (OC-R-070), leaves the connector's charging state unchanged.

**OC-R-205** — Clearing a 2.x connector's transaction by the stop shortcut, from the operator or a `C_OCPP` script, by a script's raw `TransactionEvent` `Ended` (OC-R-275), or by remote stop (OC-R-136) sets its charging state to `Idle`.

**OC-R-206** — A 2.x `TransactionEvent` with `eventType=Ended` is built after OC-R-205 or OC-R-208 sets the charging state to `Idle`, so it carries `chargingState` `Idle`.

**OC-R-207** — The 2.x `TransactionEvent` send dialog prefills `transactionInfo.chargingState` in its template with the current charging state (OC-R-198) of the connector selected in the view, or of the first connector when the charge-point level is selected.

**OC-R-208** — A 2.x reset (OC-R-071) sets the charging state of every connector it resets to `Idle`.

**OC-R-209** — A `C_OCPP` script's raw `TransactionEvent` for a 2.x connector carries that connector's current charging state (OC-R-198) as `transactionInfo.chargingState`.

**OC-R-210** — A remote stop that ends a live transaction (OC-R-136) transmits the transaction-stop message with that transaction's ID: `StopTransaction` for 1.6, `TransactionEvent` with `eventType=Ended` for 2.0.1/2.1.

**OC-R-211** — A reset (OC-R-071) transmits one transaction-stop message (OC-R-210), with the transaction's ID, for each live transaction it ends.

**OC-R-212** — A 1.6 `StopTransaction` sent under OC-R-210 or OC-R-211 carries the reason `Remote` after a remote stop, `SoftReset` after a `Soft` reset and `HardReset` after a `Hard` reset.

**OC-R-213** — A 2.x `TransactionEvent` `Ended` sent under OC-R-210 or OC-R-211 carries the stopped reason `Remote` after a remote stop and `ImmediateReset` after a reset.

**OC-R-214** — A transaction-stop message sent under OC-R-210 or OC-R-211 carries the connector's meter reading from before the remote stop or reset changed any value, as `meterStop` in 1.6 and as `meterValue` with the samples of a `MeterValues` message in 2.x.

**OC-R-215** — Whenever a transaction-stop message is transmitted, by the operator, a `C_OCPP` script, a remote stop (OC-R-210) or a reset (OC-R-211), a `StatusNotification` with the connector's current status follows it. This includes a 2.x `TransactionEvent` `Ended` written by hand.

**OC-R-216** — The client answers the remote stop or reset Call before it transmits the resulting transaction-stop message (OC-R-210, OC-R-211).

**OC-R-217** — A 2.x `TransactionEvent` `Ended` sent under OC-R-210 or OC-R-211 carries the trigger reason `RemoteStop` after a remote stop and `ResetCommand` after a reset.

**OC-R-218** — A transaction-stop message sent under OC-R-210 or OC-R-211 carries no ID token, neither `idTag` in 1.6 nor `idToken` in 2.x.

**OC-R-270** — A `C_OCPP` script's raw `TransactionEvent` for a 2.x connector carries the ID of that connector's running transaction as `transactionInfo.transactionId`.

**OC-R-271** — A `C_OCPP` script's raw `TransactionEvent` for a 2.x connector carries the next sequence number of that connector's running transaction as `seqNo`.

**OC-R-272** — A `C_OCPP` script's raw `TransactionEvent` for a 2.x connector carries the time at which it is built for sending as `timestamp`.

**OC-R-273** — A `C_OCPP` script's raw `TransactionEvent` for a 2.x connector carries that connector's EVSE ID and connector ID in `evse`.

**OC-R-274** — A script's override (SC-R-042) of a top-level scalar field of a 2.x `TransactionEvent` replaces the value the event carries without that override (OC-R-271, OC-R-272, OC-R-278, OC-E-148).

**OC-R-275** — A `C_OCPP` script's raw 2.x `TransactionEvent` with `eventType=Ended` ends the connector's transaction in the client as the stop shortcut does: the transaction and its transaction-scoped `Charge Limit` are cleared (OC-R-072), the status becomes `Available`, the charging state becomes `Idle` (OC-R-205), and a `StatusNotification` follows (OC-R-215).

**OC-R-276** — A `C_OCPP` script's raw `TransactionEvent` for a 2.x connector that has no running transaction when the event is due to be sent is not sent, whatever its `eventType`, and an Error line in the module's log names the connector and the reason (OC-R-180).

**OC-R-277** — The client transmits the actions a `C_OCPP` script calls in the order of the calls, without waiting for the answer to one before it transmits the next.

**OC-R-278** — A `C_OCPP` script's raw 2.x `TransactionEvent` without an `eventType` override carries `eventType` `Updated`.

---

## Simulated CSMS behavior

**OC-R-073** — A CSMS module answers every CS-originated Call. Four are crafted: boot notification (accepted, current time, heartbeat interval), heartbeat (current time), authorization (accept/reject status), transaction start (freshly minted unique transaction id plus accept/reject status).

**OC-R-137** — A CSMS module answers every CS-originated Call other than the four crafted in OC-R-073 with the action's `Default`-derived response.

**OC-R-074** — A CSMS maintains RFID accept-lists at two levels: one charge-point-wide, one per connector/EVSE. A connector's effective set = its own list ∪ the charge-point-wide list.

**OC-R-075** — An empty effective set accepts every tag. A non-empty set accepts only listed tags.

**OC-R-076** — An authorization request (names no connector) is checked against the charge-point-wide list ∪ **every** connector list. A transaction start (names a connector) is checked against that connector's effective set only.

**OC-R-077** — A CSMS observes every connected station's connectors from inbound traffic and tracks them per connection; connectors are not pre-configured for the server role.

**OC-R-078** — Every inbound Call and its reply, and every outbound Call and its reply, is recorded for display and logging, tagged with its charge-point/connector scope.

**OC-R-265** — When a station answers a `SetChargingProfile` with `Accepted`, the CSMS shows the limit it sent in the limit field of the profile's purpose, or in `ChargeLimit` when the purpose has no field of its own, on the connector or EVSE entry the request was sent for.

**OC-R-266** — When an observed transaction ends, the CSMS empties that entry's `ChargeLimit` (OC-R-265) and keeps its other limit fields.

---

## Module lifecycle and configuration

### Identity and config seeding

**OC-R-079** — An OCPP module instance is a charging station (client) or a management system (server), never both, speaking exactly one version.

**OC-R-080** — The OCPP version is a property of the **device config**, not the session entry: a device's scripts call version-specific actions and are version-locked.

**OC-R-081** — The session entry carries only instance name, device config path, and endpoint (scheme, ip, port, path). Version, role, timeout, security, scripts, connectors, configuration keys, and (client role) CS boot identity live in the device config.

**OC-R-103** — A charging-station (client) device config persists the CS boot identity (model, vendor, firmware version, serial number) as it persists connectors and configuration keys: `:wd`/`:write-device` writes current values.

**OC-R-140** — Loading a charging-station device config seeds the persisted CS boot identity fields (OC-R-103) into CS state, overriding built-in defaults only when the field is present.

**OC-R-104** — In OCPP 1.6, charge-point-wide state also carries four optional identity fields: SIM ICCID, SIM IMSI, meter serial number, meter type. Each is persisted by `:wd`/`:write-device` as OC-R-103. Not applicable to 2.0.1/2.1.

**OC-R-141** — Each of the four 1.6 optional identity fields (OC-R-104) is seeded on load as OC-R-140, overriding built-in defaults only when the field is present.

**OC-R-142** — Each of the four 1.6 optional identity fields (OC-R-104) that is empty is omitted from `BootNotification` entirely; valued, it is included under its wire name (`iccid`, `imsi`, `meterSerialNumber`, `meterType`).

**OC-R-227** — A client device config carries the switch `auto_boot` for the automatic boot, on when the key is missing.

**OC-R-219** — With the automatic boot off (OC-R-227), the CS sends no `BootNotification` by itself, except one that a `TriggerMessage` requests (OC-R-230).

### Start, stop and restart

**OC-R-082** — Connection or listener configuration is rebuilt from the current module spec on every start, so an edited endpoint or security section takes effect on the next start.

**OC-R-083** — A client module does **not** connect automatically; only on explicit start.

**OC-R-138** — A server module binds its listener automatically on creation.

**OC-R-139** — With `reconnect` enabled (default), a server module's failed bind (OC-R-138) does not end the module task; it retries per MB-R-051. Disabled: a failed bind ends the task with that error, surfaced to the caller.

**OC-R-124** — A CSMS server module's displayed status follows MB-R-153's three-state rule: `CONNECTED` while the listener is bound; `RECONNECTING` while the task runs but is not bound (OC-R-083); `DISCONNECTED` while the task is not running.

**OC-R-084** — Restarting a module stops the current instance and starts a new one from the current spec. Restarting a server additionally discards every observed station entry.

**OC-R-085** — Changing a module's role or version replaces the view with one built for the new role/version. Changing anything else reconfigures the running instance in place, reconnecting only if it was connected.

**OC-R-086** — Switching a client's version keeps its Lua scripts and warns they may call actions the new version lacks.

### Message log

**OC-R-087** — Each module keeps a bounded in-memory message log of the most recent 200 messages, evicting oldest first; complete history only in the configured log file.

**OC-R-088** — With file logging enabled, each message is written to the log file at most once, tracked by sequence number, so eviction from memory neither duplicates nor skips a message (OC-E-093 for the burst bound).

**OC-R-101** — Encoding an action or response to JSON for the message log never discards an encode failure silently: the failure is logged to the module's error channel before the payload degrades to JSON `null`.

**OC-R-102** — When a module view stops or (re)starts its backend for a settings change, version switch, or `stop`/`restart`, a stop or start failure is reported in the module message log at Error level, not discarded.

### Log severities

**OC-R-180** — Every line the OCPP crate passes to a module's log callback carries exactly one severity — Info, Warning or Error — chosen at the site that emits the line, never derived from the line's text.

**OC-R-192** — An OCPP crate line that no other level requirement covers carries Info when it traces a message, reports a module status change, or reports a configuration fallback (e.g. the ephemeral self-signed certificate fallback, OC-R-095) (OC-R-180).

**OC-R-193** — An OCPP crate line that no other level requirement covers carries Warning when it reports a failure confined to one connection or message (e.g. an OCPP-J framing error, a WebSocket error) (OC-R-180).

**OC-R-194** — A CS's or CSMS's line reporting that sending an action failed carries Error (OC-R-180), matching MB-R-264.

---

## Send dialogs

**OC-R-089** — Every action reachable through a send dialog is classified as exactly one of *typed* (flat property table with per-property kind, prefill source, optionality) or *raw JSON*.

**OC-R-090** — An action is raw-JSON when, and only when, its request's required fields include a nested object, or a repeated list with no optional escape hatch.

**OC-R-091** — Every raw-JSON action ships a template payload that decodes and validates against its own version's request type.

**OC-R-092** — A typed dialog always also offers a raw-JSON mode, prefilled from the current rows.

**OC-R-093** — An action whose required fields are a nested shape drivable by a few flat fields may have a typed dialog with a custom assembler folding those fields into the full nested request.

**OC-R-269** — The `SetChargingProfile` send dialog has an editable field for the charging profile's ID that starts at 1, in 1.6, 2.0.1 and 2.1.

**OC-R-094** — A dialog-assembled payload is validated by decoding against the version's request type before sending; a payload failing to decode is reported and not sent.
