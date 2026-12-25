# OCPP — Edge Cases and Known Limitations

---

## OCPP-J framing

| ID | Condition | Behavior |
|---|---|---|
| **OC-E-001** | Frame not valid JSON | framing error: logged, skipped, **connection stays up**. No id to answer |
| **OC-E-002** | Valid JSON, not an array | framing error: logged, skipped. No id to answer |
| **OC-E-003** | Message-type id not 2, 3, or 4 (or not an integer) | framing error: logged, skipped. No id to answer |
| **OC-E-004** | Malformed **Call** (type 2) with string `uniqueId`: wrong arity, or non-string `action` | logged, answered CallError `FormationViolation` with the recovered id |
| **OC-E-005** | Malformed Call, `uniqueId` not a string | logged, skipped; nothing to address a CallError to |
| **OC-E-006** | Malformed **CallResult** or **CallError** (types 3, 4) | logged, skipped; never answered, even with a readable id |
| **OC-E-007** | Extra elements beyond the expected arity | rejected; arity exact |
| **OC-E-008** | Unrecognized `errorCode` on an inbound CallError | accepted, read as `GenericError`. No error |
| **OC-E-009** | Binary / ping / pong frame | ignored; not OCPP-J |
| **OC-E-010** | WebSocket close frame | ends the connection cleanly |
| **OC-E-011** | Transport error while reading | logged; ends the connection |

---

## Connection engine

### Call and reply

| ID | Condition | Behavior |
|---|---|---|
| **OC-E-012** | Inbound Call names an action the negotiated version lacks | CallError `NotImplemented`; connection up |
| **OC-E-013** | Inbound Call payload fails to deserialize | CallError `FormationViolation` |
| **OC-E-014** | Inbound Call payload fails the version's validation rules | CallError `FormationViolation` |
| **OC-E-015** | Handler rejects an inbound Call | CallError with the handler's code, description, details; connection up |
| **OC-E-016** | Handler's response fails to encode | CallError `FormationViolation` (serialization failure) |
| **OC-E-017** | Awaited outbound Call exceeds the reply timeout | entry discarded; caller gets `GenericError` ("call timed out"); a later reply is discarded |
| **OC-E-018** | Awaited outbound Call whose action fails to encode | caller gets the encoding failure as a rejection; nothing sent |
| **OC-E-019** | Outbound Call on a closed connection | caller gets `GenericError` ("connection closed") |
| **OC-E-020** | Connection torn down with Calls in flight | **every** pending caller failed with `GenericError` ("connection terminated") |
| **OC-E-021** | Inbound CallResult/CallError for an unknown id | discarded silently |
| **OC-E-022** | Inbound reply for a fire-and-forget Call | discarded silently (no entry registered) |
| **OC-E-023** | Two replies for one id | first completes and removes the entry; second discarded |
| **OC-E-024** | Slow or blocking inbound handler | own task; cannot stall the read pump or delay other Calls |
| **OC-E-025** | Outbound frame channel full (64 pending) | sender waits; never silently dropped |
| **OC-E-026** | Command channel full (32 pending) | sender waits, except that a Call sent through `cs::Client::call_via` fails at once (OC-E-149) |

### Connection drop

| ID | Condition | Behavior |
|---|---|---|
| **OC-E-027** | Connection drops mid-call (CS or CSMS) | reader ends, role's command loop signalled, connection torn down, every pending Call failed, disconnect hook fires |
| **OC-E-028** | Connection drops on the CS | module goes offline, auto-Heartbeat and auto-MeterValues halt, heartbeat counter resets, warning logged; reconnect per OC-E-084 |
| **OC-E-029** | Connection drops on the CSMS | that connection deregistered; accept loop and other connections unaffected |
| **OC-E-030** | CS socket dropped without explicit `:stop`, then `:start` | stale handle torn down first, then a fresh dial |
| **OC-E-031** | `:start` on an already-connected CS | no-op |
| **OC-E-032** | CSMS listener fails to bind | logged at Error per OC-R-178; retry per OC-E-085 |
| **OC-E-033** | `accept()` itself errors | logged at Warning in the CSMS tab log (OC-R-188, OC-R-181); accept loop keeps running after a fixed 1 s wait (OC-R-197) |
| **OC-E-096** | `:stop` on a CS whose dial to an unresponsive peer is in flight, or on a CSMS waiting in bind or `accept()` | the pending operation is abandoned at once and the module reaches `DISCONNECTED` without waiting for the peer's TCP, TLS, or WebSocket handshake to time out (OC-R-175, OC-R-176, OC-R-177) |
| **OC-E-097** | Non-terminate command sent while a CS dial, or a CSMS bind, is in flight | parked for the duration of the attempt and delivered once it succeeds; dropped with a Warning log line in the module's tab log only if it fails (OC-R-191, OC-R-120, OC-R-181; OC-R-175, OC-R-176; the backoff wait is OC-E-084's separate case, where a command is dropped, not queued) |

---

## Security — transport

| ID | Condition | Behavior |
|---|---|---|
| **OC-E-034** | CSMS has Basic Auth, request has no `Authorization` header | HTTP **401**, handshake refused; expected credential never disclosed |
| **OC-E-035** | CSMS has Basic Auth, header mismatch | HTTP **401** |
| **OC-E-036** | CSMS has no Basic Auth, request sends one | accepted; header ignored |
| **OC-E-037** | Request lacks the version's subprotocol token | HTTP **400**, handshake refused |
| **OC-E-038** | TLS handshake fails on an accepted socket | logged at Error in the CSMS tab log with peer address (OC-R-189, OC-R-181); socket dropped. Listener keeps accepting |
| **OC-E-039** | CS connects to a TLS CSMS whose certificate is not trusted | dial fails; module reports a connect failure |
| **OC-E-042** | CSMS `ServerTlsPolicy::Mutual`, `verification` resolves to `CaFiles` with zero `ca_files` | fails at construction/`resolve()`, never at listener start (OC-R-039) |
| **OC-E-043** | CSMS `ServerTlsPolicy::Mutual` with `identity: CertSource::SelfSigned` and `verification: CaFiles` with ≥1 file | permitted; self-signed identity and client-cert CAs are independent (OC-R-040) |
| **OC-E-044** | CSMS `ServerTlsPolicy::Mutual` with self-signed certificate, `CaFiles` with zero files | fails at construction, as any zero-file `CaFiles` (OC-R-039) |
| **OC-E-049** | Configured PEM file cannot be opened, or contains no certificate or no private key | CS dial / CSMS bind fails with a TLS error, before socket work; the error names the resolved path (NF-R-069) |
| **OC-E-050** | `username` without `password` (or vice versa) | Basic Auth **not** enabled; field inert |
| **OC-E-051** | `wss://` **server** endpoint, identity `CertSource::Ephemeral` | binds with an ephemeral self-signed certificate, logs the fallback; never silently plain TCP |
| **OC-E-052** | `ws://` **client** endpoint with TLS material | material inert; connection plain |
| **OC-E-053** | `ws://` CS endpoint whose `ClientTlsPolicy` would fail validation (empty `ca_files`, `Ephemeral` identity, unreadable PEM) | connects in plaintext; policy neither validated nor loaded (OC-R-097) |
| **OC-E-054** | `ws://` **server** endpoint with `ServerTlsPolicy` other than `None` | material inert; listener plain TCP, symmetric with the `ws://` client |
| **OC-E-055** | `ServerTlsPolicy::Mutual` client certificate signed by any one of several `ca_files` | accepted; `ca_files` is a trust-anchor set, not an ordered chain (OC-R-039) |
| **OC-E-056** | `ServerTlsPolicy::Mutual` with `CertVerification::Skip`, no client certificate presented | handshake still fails: `Skip` skips the CA/identity check on a *presented* cert, does not make presenting optional (OC-R-134) |
| **OC-E-059** | Self-signed pair, once generated for a module instance | cached and reused across every bind/connect/reconnect and `:restart`/`:reload`, including a config edit leaving the source self-signed; regenerated only on a transition *into* self-signed; a fresh instance discards the cache; pair never on disk (OC-R-131/OC-R-132/OC-R-115) |
| **OC-E-060** | CS `CertVerification::CaFiles` with empty `ca_files` | refused at construction and dialog submit (OC-R-130/OC-R-154), same reasoning as the Modbus client role |
| **OC-E-061** | `CertVerification::RootStore` on a CSMS's client-certificate verification | rejected at construction, no toggle offered (OC-R-133); reasoning in MB-E-071 |

### Extra upgrade headers and connection log lines

| ID | Condition | Behavior |
|---|---|---|
| **OC-E-062** | `extra_headers` entry whose `name` collides (case-insensitively) with a client-controlled header | construction fails, naming the header (OC-R-153) |
| **OC-E-063** | `extra_headers` entry whose `name` or `value` has a byte outside the allowed grammar (e.g. CR/LF) | construction fails, naming header and field (OC-R-118) |
| **OC-E-064** | `extra_headers` on a server-role device config | inert; client-only |

---

## Security — setup dialog

| ID | Condition | Behavior |
|---|---|---|
| **OC-E-040** | Dialog client-side Root Store toggle and CA list after Skip-Verify toggled On | both hidden and excluded regardless of state, resolving to `CertVerification::Skip` (OC-R-111, OC-R-145) |
| **OC-E-041** | Dialog client-role Skip-Verify toggle while TLS selector is Off | hidden entirely; a plain or Basic-Auth-only connection has no certificate to verify (OC-R-111) |
| **OC-E-045** | Dialog server-role Self-Signed toggle (shown at TLS/mTLS) toggled On after `cert_file`/`key_file` text entered | resolved identity `CertSource::SelfSigned`, both files excluded; stored text preserved for Off (OC-R-143, OC-R-144) |
| **OC-E-046** | Dialog TLS selector moved to Off after certificate paths and CA entries entered | resolved policy `None`, no payload; every hidden widget keeps its state; displayed protocol reverts to `ws://` (OC-R-127, OC-R-163) |
| **OC-E-047** | Dialog Basic Authentication On, TLS selector Off | accepted: Profile 1, credentials over plain `ws://` (OC-R-165) |
| **OC-E-048** | Hand-written `ws://` instance whose own-role policy is not `None`, reopened in the dialog | selector shows TLS or mTLS, Protocol display shows derived `wss://`; confirming writes `wss://` back, promoting the inert pairing into a live one (OC-R-161). The instance stays inert (OC-R-042/OC-R-097) only while unedited |
| **OC-E-057** | Dialog server-role Skip Verify toggled On while mTLS selected | shared CA list hidden, resolved verification `CertVerification::Skip` regardless of entries; list preserved for Off (OC-R-151) |
| **OC-E-058** | Dialog client-role (CS) Self Signed toggled On while mTLS selected | Client Cert/Key inputs hidden, resolved identity `CertSource::SelfSigned` regardless of text; text preserved for Off (OC-R-147, OC-R-148) |

---

## Simulated Charging Station behavior

| ID | Condition | Behavior |
|---|---|---|
| **OC-E-065** | Inbound Call targets a connector/EVSE the station lacks | CallError `PropertyConstraintViolation` ("unknown connectorId"); connection up |
| **OC-E-066** | Inbound Call targets id `0`, or names none | always valid — the charge point itself |
| **OC-E-067** | Inbound Call the CS simulator does not model | **default-accepted** with the `Default`-derived response |
| **OC-E-068** | Charging profile stack level exceeds the configured maximum | rejected, nothing applied. Absent that key, no ceiling |
| **OC-E-069** | Charging profile with no limit in its schedule | accepted; no limit applied, and every stored profile stays, even one with the same ID (OC-R-251) |
| **OC-E-070** | Clear-charging-profile with an unrecognized purpose | clears nothing, answered with CallError `FormationViolation` (OC-R-027) |
| **OC-E-071** | Clear-charging-profile with no criterion at all | removes every stored profile (OC-R-068) |
| **OC-E-072** | Cancel-reservation whose id matches nothing | succeeds; nothing cleared |
| **OC-E-073** | Remote start with no connector target | falls back to the **first** connector |
| **OC-E-074** | Remote stop for a transaction id not live | succeeds; nothing stopped |
| **OC-E-075** | Configuration write to a read-only key | rejected |
| **OC-E-076** | Configuration write to an unknown key | **creates** it as writable |
| **OC-E-077** | Configuration read naming unknown keys | known ones returned; unknown listed as unknown |
| **OC-E-078** | `Accepted` BootNotification response with interval `0` or none | treated as unset: 30 s heartbeat |
| **OC-E-079** | Heartbeat interval below 1 s | clamped to 1 s |
| **OC-E-083** | 1.6 ICCID/IMSI/meter serial/meter type left empty | omitted from `BootNotification` entirely, not sent as an empty string (wire field requires length ≥ 1 when present) |
| **OC-E-098** | 2.x charging state set while the client is disconnected | the value is kept and nothing is sent. A send attempted while offline fails as any offline send does (OC-R-201) |
| **OC-E-099** | `C_OCPP` `Set` of `Charging State` with a value other than the five OCPP names | raises the Lua error `cannot set connector field 'Charging State'`, as a value of the wrong type does. The charging state stays unchanged (OC-R-198) |
| **OC-E-100** | 2.x client with no connector opens the `TransactionEvent` send dialog | the template keeps its fixed `chargingState` `Charging`, because no connector state exists to prefill it from (OC-R-207) |
| **OC-E-101** | `C_OCPP` raw `TransactionEvent` with a `transactionInfo` or `evse` override | a script can pass only strings, numbers and booleans as overrides (SC-R-042), and such a value replaces the prefilled object, so the send fails as an invalid payload (OC-R-209, OC-R-270, OC-R-273) |
| **OC-E-102** | 2.x EVSE with several connectors | the operator's charging state edit, the send dialog prefill and every client-built `TransactionEvent` for any of its connectors use the charging state of the EVSE's first connector, as the status edit and the transaction shortcuts do. A script's raw `TransactionEvent` for any of its connectors also uses the first connector's transaction, sequence number and connector ID (OC-R-270, OC-R-271, OC-R-273). The `Ended` event after a remote stop or reset, and its `StatusNotification`, use the connector that held the transaction (OC-R-210, OC-R-211, OC-R-215). A triggered `Updated` event uses the connector that holds the transaction (OC-R-234). A `C_OCPP` `Connector(id):Set` still writes connector `id` (OC-R-198, OC-R-207, OC-R-209) |
| **OC-E-103** | 2.x `Reset` with type `OnIdle`, or `ImmediateAndResume` in 2.1, during a live transaction | the transaction ends at once and is reported as for type `Immediate`. The client neither waits for the transaction to end nor resumes it, which deviates from OCPP (OC-R-071, OC-R-213). |
| **OC-E-104** | Reset of a connector without a live transaction | the connector returns to available and sends neither a stop message nor a `StatusNotification`, so the CSMS keeps the last reported status (OC-R-071, OC-R-211, OC-R-215). |
| **OC-E-105** | Connection drops after a remote stop or reset but before the stop message is sent | the transaction stays cleared, and the message is neither queued nor resent (OC-R-210, OC-R-211). |
| **OC-E-106** | CSMS rejects a transmitted transaction-stop message or never answers it | the `StatusNotification` still follows, with the connector's current status (OC-R-215). |
| **OC-E-107** | Connector removed after a remote stop or reset ended its transaction, before its `StatusNotification` is sent | the stop message is still sent, the `StatusNotification` is skipped (OC-R-215). |
| **OC-E-108** | An automatic `BootNotification` ends in a CallError or the reply timeout (OC-R-020) | the CS sends the next one 30 s after the failure (OC-R-222) |
| **OC-E-109** | An operator's, a script's or a triggered (OC-R-230) `BootNotification` ends in a CallError or the reply timeout (OC-R-020) | it does not move the time of the next automatic one (OC-R-222). |
| **OC-E-110** | `BootNotification` ends in a CallError or the reply timeout (OC-R-020) | the registration status stays unchanged (OC-R-225) |
| **OC-E-111** | `C_OCPP` `Set` of `Registration Status` | raises the error for a field that is not settable, and the status stays unchanged (OC-R-226) |
| **OC-E-112** | A client is created in the setup dialog from an existing device config file | it takes `auto_boot` from the file, and the `Auto Boot` toggle has no effect (OC-R-228) |
| **OC-E-113** | 2.x EVSE with several connectors, `BootNotification` answered `Accepted` | each connector gets its own `StatusNotification` with its own connector id and status (OC-R-224) |
| **OC-E-114** | `StatusNotification` or `MeterValues` sent through `C_OCPP` `Connector(id)` on a 2.x EVSE with several connectors | reports the connector with that connector id, not the EVSE's first connector |
| **OC-E-115** | While the client is connected, a remote stop, a reset, an operator or a script ends a transaction while the registration status (OC-R-225) is not `Accepted` | the stop message and its `StatusNotification` are transmitted, because only automatic Heartbeat and MeterValues are held back (OC-R-210, OC-R-211, OC-R-215, OC-R-220) |
| **OC-E-116** | A `TriggerMessage` arrives while the registration status (OC-R-225) is not `Accepted`, or one for `BootNotification` arrives after an `Accepted` boot | it is carried out as usual in 1.6, 2.0.1 and 2.1, because OC-R-220 and OC-R-223 restrict only automatic messages (OC-R-230). |
| **OC-E-117** | A `TriggerMessage` names connector or EVSE `0` | it is treated as naming none, because id `0` is the charge point itself (OC-R-063, OC-R-232). |
| **OC-E-118** | A `TriggerMessage` for `MeterValues` or `StatusNotification` reaches a client with no connector | it is answered `Rejected`, because there is nothing to send (OC-R-242). |
| **OC-E-119** | A 2.x `TriggerMessage` for `MeterValues`, `StatusNotification` or `TransactionEvent` names an EVSE the station has and a connector id that EVSE lacks | it is answered `Rejected` and nothing is sent (OC-R-231). An EVSE id, or in 1.6 a connector id, that the station lacks is still answered with the CallError `PropertyConstraintViolation` (OC-R-063). |
| **OC-E-120** | The connection drops after the answer to a `TriggerMessage` but before all its messages are sent | the remaining ones are neither queued nor resent (OC-R-230, OC-R-234). |
| **OC-E-121** | A connector is removed after the answer to a `TriggerMessage` but before its message is sent | that message is skipped, and those of the other connectors are still sent (OC-R-230, OC-R-238). |
| **OC-E-122** | A transaction ends after the answer to a `TriggerMessage` for `TransactionEvent` but before its event is sent | that event is skipped, even when the connector has started another transaction (OC-R-234). |
| **OC-E-123** | A `Heartbeat` is sent because of a `TriggerMessage` | it does not move the time of the next automatic one (OC-R-060, OC-R-230). |
| **OC-E-124** | A `TriggerMessage` for `TransactionEvent` arrives before the CSMS has accepted the `Started` event of a transaction | that transaction does not count as live (OC-R-234, OC-R-236). |
| **OC-E-125** | The CSMS rejects a triggered message or never answers it | the remaining messages of that `TriggerMessage` are still sent (OC-R-238, OC-R-020). |
| **OC-E-129** | Charging profile with several schedule periods | accepted; the first period's limit holds for the whole duration (OC-R-252) |
| **OC-E-130** | Charging profile of the kind `Recurring` | accepted; it runs once and does not repeat (OC-R-252) |
| **OC-E-131** | Charging profile that has already ended on arrival | accepted and stored; it is never valid (OC-R-252, OC-R-253) |
| **OC-E-132** | Limits in both A and W while `Voltage` or `Used Phases` is 0 | `Effective Charge Limit` compares only the limits in A (OC-R-260, OC-R-267) |
| **OC-E-133** | `TxProfile` without a transaction ID | belongs to the transaction running on the target connector or EVSE, in every OCPP version. If several connectors of the EVSE have one, it is the transaction of the first of them (OC-R-261) |
| **OC-E-134** | Clear-charging-profile for connector or EVSE 0 | matches only the profiles installed for 0, not those of single connectors (OC-R-068) |
| **OC-E-135** | `C_OCPP` `Set` of a limit field or of `Effective Charge Limit` | raises the error for a field that is not settable, and the value stays unchanged (OC-R-258, OC-R-262) |
| **OC-E-136** | 2.1 charging profile with the purpose `PriorityCharging` or `LocalGeneration` | accepted and stored, but shown in no limit field and left out of `Effective Charge Limit` (OC-R-250, OC-R-254, OC-R-258) |
| **OC-E-137** | Connector removed while profiles are stored for it | its `TxProfile` profiles are removed, and so are all profiles installed for its connector or EVSE ID when no other connector has that ID (OC-R-250) |
| **OC-E-138** | `Connector ID` (1.6) or `EVSE ID` (2.x) changed while profiles are stored for the old ID | the profiles keep the old ID and no longer apply to the connector (OC-R-254) |
| **OC-E-139** | Transaction started on a connector whose transaction is still running | the `TxProfile` profiles of the older transaction are removed (OC-R-072) |
| **OC-E-140** | 2.x `TxProfile` that arrives before the CSMS has confirmed the transaction start | accepted, because the transaction counts as running once its ID exists, and removed again when the start fails (OC-R-261) |
| **OC-E-141** | `:edit` confirmed while a `:stop` or `:restart` is still pending | the edit replaces that command, so the stored profiles are kept (OC-R-263, OC-R-268) |
| **OC-E-142** | 1.6 `TxProfile` that arrives right after the `StartTransaction` answer, before the CS has stored its transaction ID | answered `Rejected`, because the transaction counts as running only once the CS has stored the ID (OC-R-261) |
| **OC-E-143** | `C_OCPP` raw 2.x `TransactionEvent` with a `seqNo` override | the event carries the override, and the transaction's own count advances as if there were no override (OC-R-271, OC-R-274). |
| **OC-E-144** | `C_OCPP` raw 2.x `TransactionEvent` whose overrides make the payload invalid | nothing is sent, the transaction's sequence number does not advance, and an `Ended` leaves the transaction running (OC-R-271, OC-R-275). |
| **OC-E-145** | `C_OCPP` raw 2.x `TransactionEvent` with a valid payload whose send fails, for example while offline | the event uses up its sequence number, and an `Ended` still ends the transaction, as the stop shortcut does (OC-R-271, OC-R-275). |
| **OC-E-146** | `C_OCPP` raw 2.x `TransactionEvent` with `eventType` `Started` during a running transaction | nothing is sent, the sequence number does not advance, and an Error line in the module's log names the connector and points to `StartTransaction` (OC-R-276). |
| **OC-E-147** | `C_OCPP` raw 2.x `TransactionEvent` on a connector ID the station does not have | the event uses the first connector of EVSE 1, or the station's first connector when there is no EVSE 1, as the start shortcut does (OC-R-270). |
| **OC-E-148** | `C_OCPP` raw 2.x `TransactionEvent` without a `triggerReason` override | the event carries `Authorized` in 2.0.1 and `AbnormalCondition` in 2.1, the first value of each version's list (OC-R-274). |
| **OC-E-149** | More messages at once than the client's queue of 32 unsent messages takes | each message that finds the queue full fails at once and is reported like any other failed send of that message (OC-R-277). |

---

## Simulated CSMS behavior

| ID | Condition | Behavior |
|---|---|---|
| **OC-E-080** | RFID accept-lists all empty | every tag accepted (open mode) |
| **OC-E-081** | Tag listed only on connector A, presented at connector B | rejected at B, not inherited sideways; but it **does** authorize a connector-less authorization request, which unions every list |

---

## Module lifecycle and configuration

| ID | Condition | Behavior |
|---|---|---|
| **OC-E-082** | Message buffer exceeds 200 messages | oldest evicted. Messages teed to the log file each refresh tick, so an evicted message is still logged if it survived until the next tick (OC-E-093) |

---

## Known limitations

### CS reconnect resets on handshake, not on message exchange

**OC-E-084** — A CS reconnects on a failed dial or dropped connection with the shared bounded-exponential-backoff driver (MB-R-051; OC-R-048, OC-R-105–107), governed by `reconnect` (default enabled). A non-terminate command sent while backing off is dropped, not queued (MB-R-054). Backoff resets to 1 s as soon as the WebSocket handshake completes, before any OCPP message (OC-R-105): a peer that accepts the socket and immediately drops it, every time, sees the backoff reset on every attempt — retrying near 1 s — rather than growing as it would if reset required a message exchange.

### CSMS bind retry

**OC-E-085** — A CSMS whose bind fails retries with the shared backoff driver (OC-R-139, OC-R-108–109). A server still binds **automatically on creation** (OC-R-138). Governed by the same `reconnect` field as the CS role (default enabled); disabled, a failed bind ends the module task (MB-R-130–134).

### Unbounded connections and no idle timeout

**OC-E-086** — A CSMS serves any number of concurrent connections, no cap, no idle timeout. A station that connects and goes silent holds its connection and registry entry indefinitely.

### No version-neutral semantic layer

**OC-E-087** — Deliberately no neutral abstraction over the three versions. The surface is the per-version action set, so every action can be listed and every raw payload inspected; sharing between 2.0.1 and 2.1 is plain shared functions. Consequence: adding a version means adding its action table, inbound handlers, and action-spec module — no single seam makes it free.

### `NotifyPeriodicEventStream` is not an action

**OC-E-088** — OCPP 2.1's `NotifyPeriodicEventStream` is a one-way streaming datagram with no request/response pair, so it cannot be an action-table entry. Absent from the 90-action set; can be neither sent nor received.

### The RFID accept-list is the only CSMS authorization model

**OC-E-089** — The simulated CSMS accepts or rejects a tag purely by list membership. No local auth list, auth cache, expiry, parent id tag, or group-id handling; those actions are default-accepted, changing no CSMS state.

### Server-side configuration is transient

**OC-E-090** — A CSMS's observed state (station entries, connectors, per-station configuration) is discarded on `:stop` and `:restart`, never written to the device config. Only RFID accept-lists persist. The client role persists its connector table and configuration-key store.

### Connector count is unbounded

**OC-E-091** — Nothing caps the connectors a client-role device config declares or that may be added at runtime.

### A stale reply is silently dropped

**OC-E-092** — A reply arriving after its Call timed out finds no entry and is discarded with no log line. Caller's side: the Call failed; wire's side: the peer answered.

### A message burst larger than the buffer can lose log lines

**OC-E-093** — Messages are teed from memory into the log file once per refresh tick (~100 ms), by sequence number. A message both created **and** evicted between two ticks (more than 200 messages in one tick) never reaches the file. Unreachable at any realistic OCPP rate.

### A cancelled inbound Call handler's side effects may have partially applied

**OC-E-094** — Teardown (OC-R-121) aborts an in-flight handler rather than waiting. A side effect already begun is not rolled back; only the reply is guaranteed never sent.

### The CS and CSMS connection drivers stay separate

**OC-E-095** — `cs::core::run` and `csms::core::run_connection` share a skeleton (build dispatch, start connection, `on_connected`, `select!` loop over commands, `shutdown`, `on_disconnected`) and are deliberately not unified: differences thread through the whole body, not the ends. CSMS carries a `ConnectionId` into every handler call (`on_connected(conn)`, `handle_call(conn, action)`, `on_disconnected(conn)`), so `CsActionHandler` and `CsmsActionHandler` have different signatures and no single generic bound covers both without an adapter trait. CS returns `RunEnd::{Terminated, Disconnected}`, which its retry loop classifies to stop or back off; CSMS returns `()` and deregisters from the registry. Command enums differ in name and variants. Consequence: a change to the duplex loop is made twice — unifying costs a handler-adapter trait plus a generic over the return type to save ~45 lines across two 90-line files, and would obscure the retry-classification contract `RunEnd` makes explicit. `wait_backoff` in `ferrowl-util` is already shared: a utility over a channel and a clock, not a lifecycle abstraction spanning the roles.
