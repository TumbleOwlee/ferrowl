//! Low-level layer: a CSMS server and a CS client exchange Calls in both directions over a real
//! websocket loopback, OCPP 1.6. Mirrors `ferrowl-modbus/tests/tcp_loopback.rs`.

// Integration-test crate: an unwrap that fails is the test failing, same as an assertion.
#![allow(clippy::unwrap_used)]
#![cfg(feature = "v1_6")]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ferrowl_ocpp::cs::{self, CsActionHandler};
use ferrowl_ocpp::csms::{self, CsmsActionHandler};
use ferrowl_ocpp::{Action16, CallError, CallErrorCode, Response16, V1_6, Version};
use ferrowl_test_support::{wait_until, within};
use serde_json::json;
use tokio::time::sleep;

/// Upper bound on each test, sized for coverage-instrumented builds on a loaded machine; each `wait_until` inside polls for up to 10 s.
const TEST_LIMIT: Duration = Duration::from_secs(60);

/// No-op log sink.
fn sink() -> impl ferrowl_ocpp::LogFn + Clone {
    |_level: ferrowl_ocpp::Level, _s: String| async move {}
}

type Captured = Arc<parking_lot::Mutex<Vec<(ferrowl_ocpp::Level, String)>>>;

/// A `LogFn` that records every line into a shared buffer for assertions.
fn recording_log() -> (impl ferrowl_ocpp::LogFn + Clone, Captured) {
    let lines = Arc::new(parking_lot::Mutex::new(
        Vec::<(ferrowl_ocpp::Level, String)>::new(),
    ));
    let sink = lines.clone();
    let log = move |level: ferrowl_ocpp::Level, s: String| {
        let sink = sink.clone();
        async move {
            sink.lock().push((level, s));
        }
    };
    (log, lines)
}

/// CSMS handler answering the three CS-initiated actions used by this test.
struct TestCsms;

impl CsmsActionHandler<V1_6> for TestCsms {
    async fn handle_call(
        &self,
        _conn: csms::ConnectionId,
        action: Action16,
    ) -> Result<Response16, CallError> {
        match action {
            Action16::BootNotification(_) => Ok(Response16::BootNotification(
                serde_json::from_value(json!({
                    "currentTime": "2026-01-01T00:00:00Z",
                    "interval": 300,
                    "status": "Accepted"
                }))
                .unwrap(),
            )),
            Action16::Heartbeat(_) => Ok(Response16::Heartbeat(
                serde_json::from_value(json!({ "currentTime": "2026-01-01T00:00:00Z" })).unwrap(),
            )),
            Action16::StatusNotification(_) => Ok(Response16::StatusNotification(
                serde_json::from_value(json!({})).unwrap(),
            )),
            _ => Err(CallError::new(CallErrorCode::NotImplemented, "unsupported")),
        }
    }
}

/// CS handler that records whether it received a server-initiated `RemoteStartTransaction`.
#[derive(Clone)]
struct TestCs {
    remote_start_seen: Arc<AtomicBool>,
}

impl CsActionHandler<V1_6> for TestCs {
    async fn handle_call(&self, action: Action16) -> Result<Response16, CallError> {
        match action {
            Action16::RemoteStartTransaction(_) => {
                self.remote_start_seen.store(true, Ordering::SeqCst);
                Ok(Response16::RemoteStartTransaction(
                    serde_json::from_value(json!({ "status": "Accepted" })).unwrap(),
                ))
            }
            _ => Err(CallError::new(CallErrorCode::NotImplemented, "unsupported")),
        }
    }
}

/// Spawn a CSMS server on an OS-assigned port and return it.
async fn start_server() -> csms::Server<V1_6> {
    csms::ServerBuilder::<V1_6>::new(
        csms::Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            timeout_ms: 2000,
            reconnect: true,
            basic_auth: None,
            tls: Default::default(),
        },
        ferrowl_ocpp::new_self_signed_cache(),
    )
    .spawn(TestCsms, sink())
    .await
    .expect("server failed to bind")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-R-014 — the 1.6 connection is full-duplex: CS and CSMS each originate Calls on the same socket.
/// OC-R-043 — the CS dials the full websocket URL advertising its version's subprotocol token (the CSMS only accepts it because the token matches).
/// OC-R-045 — the CS accepts commands while connected: send a Call and await its typed reply, and terminate.
/// OC-R-046 — the CS answers CSMS-originated Calls through its handler.
/// OC-R-047 — terminating the CS tears the connection down and ends the client task successfully.
/// OC-R-049 — the CSMS binds a TCP listener on a configured host/port (port 0 → OS-assigned) and its bound address is retrievable via `local_addr`.
/// OC-R-056 — the CSMS handler is told which connection each Call arrived on (its `ConnectionId` argument).
async fn cs_calls_csms_and_csms_calls_cs() {
    within(TEST_LIMIT, async {
        let server = start_server().await;
        let url = format!(
            "ws://{}/ocpp/CS001",
            wait_until(
                "CSMS listener bind",
                Duration::from_millis(20),
                Duration::from_secs(10),
                || server.local_addr()
            )
            .await
        );

        let remote_start_seen = Arc::new(AtomicBool::new(false));
        let client = cs::ClientBuilder::<V1_6>::new(
            std::sync::Arc::new(tokio::sync::RwLock::new(cs::Config {
                extra_headers: Vec::new(),
                url,
                reconnect: true,
                timeout_ms: 2000,
                basic_auth: None,
                tls: Default::default(),
            })),
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(
            TestCs {
                remote_start_seen: remote_start_seen.clone(),
            },
            sink(),
            sink(),
        )
        .await
        .expect("client failed to connect");

        // CS -> CSMS: BootNotification.
        let boot = Action16::BootNotification(
            serde_json::from_value(json!({
                "chargePointModel": "Model-1",
                "chargePointVendor": "Ferrowl"
            }))
            .unwrap(),
        );
        let resp = client.call(boot).await.expect("boot call failed");
        match resp {
            Response16::BootNotification(r) => {
                let v = serde_json::to_value(&r).unwrap();
                assert_eq!(v["status"], "Accepted");
            }
            _ => panic!("unexpected response variant"),
        }

        // CS -> CSMS: Heartbeat and StatusNotification (prove macro dispatch over several variants).
        let hb = Action16::Heartbeat(serde_json::from_value(json!({})).unwrap());
        assert!(matches!(
            client.call(hb).await.unwrap(),
            Response16::Heartbeat(_)
        ));

        let status = Action16::StatusNotification(
            serde_json::from_value(json!({
                "connectorId": 1,
                "errorCode": "NoError",
                "status": "Available"
            }))
            .unwrap(),
        );
        assert!(matches!(
            client.call(status).await.unwrap(),
            Response16::StatusNotification(_)
        ));

        // CSMS -> CS: server-initiated RemoteStartTransaction (reverse direction).
        let conn = wait_until(
            "CS connection",
            Duration::from_millis(20),
            Duration::from_secs(10),
            || server.registry().connection_ids().first().copied(),
        )
        .await;
        let remote_start = Action16::RemoteStartTransaction(
            serde_json::from_value(json!({ "idTag": "TAG1" })).unwrap(),
        );
        let resp = server
            .call(conn, remote_start)
            .await
            .expect("remote start call failed");
        assert!(matches!(resp, Response16::RemoteStartTransaction(_)));
        assert!(
            remote_start_seen.load(Ordering::SeqCst),
            "CS handler should have seen the server-initiated call"
        );

        // Graceful shutdown of both sides.
        client.terminate().await.expect("client terminate failed");
        server.terminate().await.expect("server terminate failed");
    })
    .await;
}

/// CS handler whose `RemoteStartTransaction` handler sleeps far longer than any reasonable
/// teardown bound, so a terminate that has to wait for it to finish would be trivially
/// detectable as a test timeout.
struct SlowCs {
    started: Arc<tokio::sync::Notify>,
}

impl CsActionHandler<V1_6> for SlowCs {
    async fn handle_call(&self, action: Action16) -> Result<Response16, CallError> {
        match action {
            Action16::RemoteStartTransaction(_) => {
                self.started.notify_one();
                sleep(Duration::from_secs(30)).await;
                Ok(Response16::RemoteStartTransaction(
                    serde_json::from_value(json!({ "status": "Accepted" })).unwrap(),
                ))
            }
            _ => Err(CallError::new(CallErrorCode::NotImplemented, "unsupported")),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-R-121 — connection teardown aborts an in-flight inbound Call handler instead of awaiting
/// it, so terminate() cannot be made to hang by a slow (or stuck) handler.
async fn terminate_does_not_block_on_in_flight_handler() {
    within(TEST_LIMIT, async {
        let server = start_server().await;
        let url = format!(
            "ws://{}/ocpp/CS002",
            wait_until(
                "CSMS listener bind",
                Duration::from_millis(20),
                Duration::from_secs(10),
                || server.local_addr()
            )
            .await
        );

        let started = Arc::new(tokio::sync::Notify::new());
        let client = cs::ClientBuilder::<V1_6>::new(
            std::sync::Arc::new(tokio::sync::RwLock::new(cs::Config {
                extra_headers: Vec::new(),
                url,
                reconnect: true,
                timeout_ms: 2000,
                basic_auth: None,
                tls: Default::default(),
            })),
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(
            SlowCs {
                started: started.clone(),
            },
            sink(),
            sink(),
        )
        .await
        .expect("client failed to connect");

        let conn = wait_until(
            "CS connection",
            Duration::from_millis(20),
            Duration::from_secs(10),
            || server.registry().connection_ids().first().copied(),
        )
        .await;
        let remote_start = Action16::RemoteStartTransaction(
            serde_json::from_value(json!({ "idTag": "TAG1" })).unwrap(),
        );
        // Fire-and-forget from the server side, via `Command::SendToConnection` — unlike
        // `Server::call`, this does not wait for a reply, so it cannot itself hang on the CS handler
        // that never replies (it gets aborted mid-sleep).
        server
            .send(csms::Command::SendToConnection(conn, remote_start))
            .await
            .expect("send failed");

        started.notified().await; // the handler is genuinely in flight, not just queued

        tokio::time::timeout(Duration::from_millis(500), client.terminate())
            .await
            .expect("terminate() must not block on the in-flight handler")
            .expect("client terminate failed");

        server.terminate().await.expect("server terminate failed");
    })
    .await;
}

/// CS handler whose answer to `RemoteStopTransaction` carries a follow-up that sends a
/// `StopTransaction` over the client's own command channel.
#[derive(Clone)]
struct FollowUpCs {
    cmd_tx: Arc<std::sync::OnceLock<tokio::sync::mpsc::Sender<cs::Command<V1_6>>>>,
}

impl CsActionHandler<V1_6> for FollowUpCs {
    async fn handle_call(&self, _action: Action16) -> Result<Response16, CallError> {
        Ok(<V1_6 as Version>::default_response("RemoteStopTransaction").unwrap())
    }

    async fn handle_call_with_follow_up(
        &self,
        action: Action16,
    ) -> (Result<Response16, CallError>, Option<cs::FollowUp>) {
        let answer = self.handle_call(action).await;
        let cmd_tx = self
            .cmd_tx
            .get()
            .expect("sender stored before the Call")
            .clone();
        let follow_up: cs::FollowUp = Box::pin(async move {
            let stop = Action16::StopTransaction(
                serde_json::from_value(json!({
                    "meterStop": 0,
                    "timestamp": "2026-01-01T00:00:00Z",
                    "transactionId": 7
                }))
                .unwrap(),
            );
            let _ = cs::Client::<V1_6>::call_via(&cmd_tx, stop).await;
        });
        (answer, Some(follow_up))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-R-216 — the answer is on the wire before the Call the follow-up sends.
async fn it_follow_up_is_sent_after_the_answer() {
    within(TEST_LIMIT, async {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ocpp/CS003", listener.local_addr().unwrap());
        let cmd_tx = Arc::new(std::sync::OnceLock::new());

        let builder = cs::ClientBuilder::<V1_6>::new(
            Arc::new(tokio::sync::RwLock::new(cs::Config {
                extra_headers: Vec::new(),
                url,
                reconnect: true,
                timeout_ms: 2000,
                basic_auth: None,
                tls: Default::default(),
            })),
            ferrowl_ocpp::new_self_signed_cache(),
        );
        let accept = async {
            let (stream, _) = listener.accept().await.unwrap();
            // The callback's signature is tungstenite's. Remove once its error response is small
            // enough for clippy or is boxed.
            #[allow(clippy::result_large_err)]
            tokio_tungstenite::accept_hdr_async(stream, |_: &Request, mut res: Response| {
                res.headers_mut()
                    .insert("Sec-WebSocket-Protocol", "ocpp1.6".parse().unwrap());
                Ok(res)
            })
            .await
            .expect("handshake failed")
        };
        let connect = builder.spawn(
            FollowUpCs {
                cmd_tx: cmd_tx.clone(),
            },
            sink(),
            sink(),
        );
        let (client, mut ws) = tokio::join!(connect, accept);
        let client = client.expect("client failed to connect");
        cmd_tx.set(client.sender()).expect("sender stored once");

        ws.send(Message::text(
            r#"[2,"1","RemoteStopTransaction",{"transactionId":7}]"#,
        ))
        .await
        .expect("send failed");

        let mut frames = Vec::new();
        while frames.len() < 2 {
            let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .unwrap_or_else(|_| panic!("frame missing after {frames:?}"))
                .expect("stream closed")
                .expect("websocket error");
            if let Message::Text(text) = frame {
                frames.push(text.as_str().to_owned());
            }
        }
        assert!(frames[0].starts_with(r#"[3,"1""#), "{frames:?}");
        let call: serde_json::Value = serde_json::from_str(&frames[1]).unwrap();
        assert_eq!((&call[0], &call[2]), (&json!(2), &json!("StopTransaction")));

        client.terminate().await.expect("client terminate failed");
    })
    .await;
}

/// CS handler whose follow-up reports that it started, then waits until it is released.
#[derive(Clone)]
struct BlockingFollowUpCs {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    finished: Arc<AtomicBool>,
}

impl CsActionHandler<V1_6> for BlockingFollowUpCs {
    async fn handle_call(&self, _action: Action16) -> Result<Response16, CallError> {
        Ok(<V1_6 as Version>::default_response("RemoteStopTransaction").unwrap())
    }

    async fn handle_call_with_follow_up(
        &self,
        action: Action16,
    ) -> (Result<Response16, CallError>, Option<cs::FollowUp>) {
        let answer = self.handle_call(action).await;
        let this = self.clone();
        let follow_up: cs::FollowUp = Box::pin(async move {
            this.started.notify_one();
            this.release.notified().await;
            this.finished.store(true, Ordering::SeqCst);
        });
        (answer, Some(follow_up))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-E-105 — a teardown drops the unfinished follow-up, so it sends nothing later.
async fn it_teardown_drops_the_follow_up() {
    within(TEST_LIMIT, async {
        let server = start_server().await;
        let url = format!(
            "ws://{}/ocpp/CS004",
            wait_until(
                "CSMS listener bind",
                Duration::from_millis(20),
                Duration::from_secs(10),
                || server.local_addr()
            )
            .await
        );

        let handler = BlockingFollowUpCs {
            started: Default::default(),
            release: Default::default(),
            finished: Default::default(),
        };
        let client = cs::ClientBuilder::<V1_6>::new(
            Arc::new(tokio::sync::RwLock::new(cs::Config {
                extra_headers: Vec::new(),
                url,
                reconnect: true,
                timeout_ms: 2000,
                basic_auth: None,
                tls: Default::default(),
            })),
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(handler.clone(), sink(), sink())
        .await
        .expect("client failed to connect");

        let conn = wait_until(
            "CS connection",
            Duration::from_millis(20),
            Duration::from_secs(10),
            || server.registry().connection_ids().first().copied(),
        )
        .await;
        let remote_stop = Action16::RemoteStopTransaction(
            serde_json::from_value(json!({ "transactionId": 7 })).unwrap(),
        );
        server
            .send(csms::Command::SendToConnection(conn, remote_stop))
            .await
            .expect("send failed");

        tokio::time::timeout(Duration::from_secs(5), handler.started.notified())
            .await
            .expect("the follow-up never ran");

        tokio::time::timeout(Duration::from_millis(500), client.terminate())
            .await
            .expect("terminate() must not block on the follow-up")
            .expect("client terminate failed");
        handler.release.notify_one();
        sleep(Duration::from_millis(100)).await;
        assert!(!handler.finished.load(Ordering::SeqCst));

        server.terminate().await.expect("server terminate failed");
    })
    .await;
}

/// A malformed Call whose `uniqueId` is still readable must come back as a `CallError` — leaving
/// it unanswered strands the peer until its own call timeout fires. Driven over a raw websocket,
/// since the typed client cannot produce a malformed frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-R-098 — a malformed but identifiable inbound Call is answered with a CallError carrying its recovered id.
async fn malformed_call_with_recoverable_id_gets_call_error() {
    within(TEST_LIMIT, async {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let server = start_server().await;
        let url = format!(
            "ws://{}/ocpp/CS001",
            wait_until(
                "CSMS listener bind",
                Duration::from_millis(20),
                Duration::from_secs(10),
                || server.local_addr()
            )
            .await
        );
        let mut request = url.into_client_request().expect("bad url");
        request
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", "ocpp1.6".parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(request)
            .await
            .expect("raw websocket connect failed");

        // Arity-3 Call: the decoder rejects it, but "bad-1" survives.
        ws.send(Message::text("[2, \"bad-1\", \"Heartbeat\"]"))
            .await
            .expect("send failed");

        let reply = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("no reply: the peer was left to time out")
            .expect("stream closed without a reply")
            .expect("websocket error");
        let v: serde_json::Value =
            serde_json::from_str(reply.into_text().unwrap().as_str()).expect("reply is not JSON");

        assert_eq!(v[0], 4, "expected a CallError frame");
        assert_eq!(v[1], "bad-1", "CallError must carry the recovered id");
        assert_eq!(v[2], "FormationViolation");

        server.terminate().await.expect("server terminate failed");
    })
    .await;
}

/// A CSMS whose handler records the actions it saw and can be told to sleep on Heartbeat, so tests
/// can observe fire-and-forget delivery and that a slow handler does not block the read pump.
#[derive(Clone)]
struct RecordingCsms {
    seen: Arc<std::sync::Mutex<Vec<String>>>,
    slow_heartbeat: bool,
}

impl CsmsActionHandler<V1_6> for RecordingCsms {
    async fn handle_call(
        &self,
        _conn: csms::ConnectionId,
        action: Action16,
    ) -> Result<Response16, CallError> {
        match action {
            Action16::Heartbeat(_) => {
                if self.slow_heartbeat {
                    sleep(Duration::from_millis(700)).await;
                }
                self.seen.lock().unwrap().push("Heartbeat".to_owned());
                Ok(Response16::Heartbeat(
                    serde_json::from_value(json!({ "currentTime": "2026-01-01T00:00:00Z" }))
                        .unwrap(),
                ))
            }
            Action16::StatusNotification(_) => {
                self.seen
                    .lock()
                    .unwrap()
                    .push("StatusNotification".to_owned());
                Ok(Response16::StatusNotification(
                    serde_json::from_value(json!({})).unwrap(),
                ))
            }
            _ => Err(CallError::new(CallErrorCode::NotImplemented, "unsupported")),
        }
    }
}

/// Connect a raw websocket (advertising the 1.6 subprotocol) to `url`, bypassing the typed client so
/// a test can send hand-crafted frames.
async fn raw_connect(
    url: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = url.into_client_request().expect("bad url");
    request
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", "ocpp1.6".parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(request)
        .await
        .expect("raw websocket connect failed");
    ws
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-R-025 — a handler rejecting an inbound Call sends a CallError back and leaves the connection intact (a later Call still succeeds).
async fn handler_rejection_is_call_error_and_keeps_connection() {
    within(TEST_LIMIT, async {
        let server = start_server().await;
        let url = format!(
            "ws://{}/ocpp/CS001",
            wait_until(
                "CSMS listener bind",
                Duration::from_millis(20),
                Duration::from_secs(10),
                || server.local_addr()
            )
            .await
        );
        let client = cs::ClientBuilder::<V1_6>::new(
            std::sync::Arc::new(tokio::sync::RwLock::new(cs::Config {
                extra_headers: Vec::new(),
                url,
                reconnect: true,
                timeout_ms: 2000,
                basic_auth: None,
                tls: Default::default(),
            })),
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(
            TestCs {
                remote_start_seen: Arc::new(AtomicBool::new(false)),
            },
            sink(),
            sink(),
        )
        .await
        .expect("client failed to connect");

        // TestCsms rejects Authorize (its `_` arm) with a CallError.
        let authorize =
            Action16::Authorize(serde_json::from_value(json!({ "idTag": "TAG1" })).unwrap());
        assert!(client.call(authorize).await.is_err());

        // The connection survived: a supported Call still works.
        let hb = Action16::Heartbeat(serde_json::from_value(json!({})).unwrap());
        assert!(matches!(
            client.call(hb).await.unwrap(),
            Response16::Heartbeat(_)
        ));

        client.terminate().await.expect("terminate");
        server.terminate().await.expect("server terminate");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-R-027 — an inbound Call whose payload fails to deserialize into the action's request type is answered with CallError `FormationViolation`.
async fn bad_payload_is_formation_violation() {
    within(TEST_LIMIT, async {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let server = start_server().await;
        let url = format!(
            "ws://{}/ocpp/CS001",
            wait_until(
                "CSMS listener bind",
                Duration::from_millis(20),
                Duration::from_secs(10),
                || server.local_addr()
            )
            .await
        );
        let mut ws = raw_connect(&url).await;

        // Valid frame + valid action name, but the payload is missing BootNotification's required fields.
        ws.send(Message::text("[2, \"p1\", \"BootNotification\", {}]"))
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("no reply")
            .expect("stream closed")
            .expect("ws error");
        let v: serde_json::Value =
            serde_json::from_str(reply.into_text().unwrap().as_str()).unwrap();
        assert_eq!(v[0], 4, "expected a CallError");
        assert_eq!(v[1], "p1");
        assert_eq!(v[2], "FormationViolation");

        server.terminate().await.expect("server terminate");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-R-024 — a malformed inbound frame that cannot be answered is logged and skipped without tearing the connection down.
/// OC-R-013 — non-text frames (binary) are ignored rather than treated as OCPP-J payloads.
async fn malformed_and_binary_frames_do_not_tear_down() {
    within(TEST_LIMIT, async {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let server = start_server().await;
        let url = format!(
            "ws://{}/ocpp/CS001",
            wait_until(
                "CSMS listener bind",
                Duration::from_millis(20),
                Duration::from_secs(10),
                || server.local_addr()
            )
            .await
        );
        let mut ws = raw_connect(&url).await;

        // Unrecoverable text (not JSON) — logged and skipped, no reply, no teardown.
        ws.send(Message::text("this is not json")).await.unwrap();
        // A binary frame — ignored as a non-OCPP-J payload.
        ws.send(Message::binary(vec![1u8, 2, 3])).await.unwrap();

        // The connection still works: a valid Heartbeat Call is answered.
        ws.send(Message::text("[2, \"ok1\", \"Heartbeat\", {}]"))
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("no reply: connection was torn down")
            .expect("stream closed")
            .expect("ws error");
        let v: serde_json::Value =
            serde_json::from_str(reply.into_text().unwrap().as_str()).unwrap();
        assert_eq!(v[0], 3, "expected a CallResult");
        assert_eq!(v[1], "ok1");

        server.terminate().await.expect("server terminate");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-R-020 — an awaited outbound Call that the peer never answers in time is rejected once the reply timeout expires.
async fn awaited_call_times_out() {
    within(TEST_LIMIT, async {
        // Server whose Heartbeat handler sleeps well past the client's reply timeout.
        let server = csms::ServerBuilder::<V1_6>::new(
            csms::Config {
                host: "127.0.0.1".to_owned(),
                port: 0,
                timeout_ms: 2000,
                reconnect: true,
                basic_auth: None,
                tls: Default::default(),
            },
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(
            RecordingCsms {
                seen: Arc::new(std::sync::Mutex::new(Vec::new())),
                slow_heartbeat: true,
            },
            sink(),
        )
        .await
        .expect("server failed to bind");
        let url = format!(
            "ws://{}/ocpp/CS001",
            wait_until(
                "CSMS listener bind",
                Duration::from_millis(20),
                Duration::from_secs(10),
                || server.local_addr()
            )
            .await
        );

        // Short client timeout: the slow (700ms) handler cannot answer before it fires.
        let client = cs::ClientBuilder::<V1_6>::new(
            std::sync::Arc::new(tokio::sync::RwLock::new(cs::Config {
                extra_headers: Vec::new(),
                url,
                reconnect: true,
                timeout_ms: 150,
                basic_auth: None,
                tls: Default::default(),
            })),
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(
            TestCs {
                remote_start_seen: Arc::new(AtomicBool::new(false)),
            },
            sink(),
            sink(),
        )
        .await
        .expect("client connect");

        let hb = Action16::Heartbeat(serde_json::from_value(json!({})).unwrap());
        assert!(client.call(hb).await.is_err(), "call should have timed out");

        client.terminate().await.expect("terminate");
        server.terminate().await.expect("server terminate");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-R-021 — a Call sent fire-and-forget (`notify`) delivers to the peer with no reply awaited by the caller.
/// OC-R-016 — a slow handler does not block the read pump: a later Call is answered while an earlier fire-and-forget is still being handled.
/// OC-R-015 — the two outbound frames (the fire and the awaited Call) are serialized through the single writer, so both arrive well-formed and are answered.
async fn fire_and_forget_delivers_without_blocking_reads() {
    within(TEST_LIMIT, async {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = csms::ServerBuilder::<V1_6>::new(
            csms::Config {
                host: "127.0.0.1".to_owned(),
                port: 0,
                timeout_ms: 2000,
                reconnect: true,
                basic_auth: None,
                tls: Default::default(),
            },
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(
            RecordingCsms {
                seen: seen.clone(),
                slow_heartbeat: true,
            },
            sink(),
        )
        .await
        .expect("server failed to bind");
        let url = format!(
            "ws://{}/ocpp/CS001",
            wait_until(
                "CSMS listener bind",
                Duration::from_millis(20),
                Duration::from_secs(10),
                || server.local_addr()
            )
            .await
        );
        let client = cs::ClientBuilder::<V1_6>::new(
            std::sync::Arc::new(tokio::sync::RwLock::new(cs::Config {
                extra_headers: Vec::new(),
                url,
                reconnect: true,
                timeout_ms: 2000,
                basic_auth: None,
                tls: Default::default(),
            })),
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(
            TestCs {
                remote_start_seen: Arc::new(AtomicBool::new(false)),
            },
            sink(),
            sink(),
        )
        .await
        .expect("client connect");

        // Fire a slow Heartbeat without awaiting, then immediately await a fast StatusNotification.
        let hb = Action16::Heartbeat(serde_json::from_value(json!({})).unwrap());
        client.notify(hb).await.expect("notify");
        let status = Action16::StatusNotification(
            serde_json::from_value(json!({
                "connectorId": 1, "errorCode": "NoError", "status": "Available"
            }))
            .unwrap(),
        );
        // The status reply comes back even though the heartbeat handler is still sleeping — proving the
        // read pump is not blocked by the in-flight slow handler.
        assert!(matches!(
            client.call(status).await.unwrap(),
            Response16::StatusNotification(_)
        ));

        // Give the slow heartbeat time to finish; the fire-and-forget did reach the server.
        sleep(Duration::from_millis(900)).await;
        assert!(seen.lock().unwrap().iter().any(|a| a == "Heartbeat"));

        client.terminate().await.expect("terminate");
        server.terminate().await.expect("server terminate");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-R-032 — a CSMS rejects an upgrade that does not advertise the version's subprotocol token (HTTP 400), and echoes the token on acceptance.
async fn csms_requires_and_echoes_subprotocol() {
    within(TEST_LIMIT, async {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let server = start_server().await;
        let url = format!(
            "ws://{}/ocpp/CS001",
            wait_until(
                "CSMS listener bind",
                Duration::from_millis(20),
                Duration::from_secs(10),
                || server.local_addr()
            )
            .await
        );

        // No Sec-WebSocket-Protocol header → the upgrade is rejected.
        let bare = url.clone().into_client_request().expect("bad url");
        assert!(
            tokio_tungstenite::connect_async(bare).await.is_err(),
            "upgrade without the subprotocol token must be rejected"
        );

        // With the token → accepted, and the response echoes it.
        let mut request = url.into_client_request().expect("bad url");
        request
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", "ocpp1.6".parse().unwrap());
        let (_ws, resp) = tokio_tungstenite::connect_async(request)
            .await
            .expect("upgrade with the token should succeed");
        assert_eq!(
            resp.headers()
                .get("sec-websocket-protocol")
                .and_then(|v| v.to_str().ok()),
            Some("ocpp1.6")
        );

        server.terminate().await.expect("server terminate");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-R-051 — each accepted connection gets an opaque, monotonically increasing id from 1; the charge-point identity is kept as metadata, not the key, so duplicate identities never collide.
async fn connection_ids_are_monotonic_and_identity_is_metadata() {
    within(TEST_LIMIT, async {
        let server = start_server().await;
        let addr = wait_until(
            "CSMS listener bind",
            Duration::from_millis(20),
            Duration::from_secs(10),
            || server.local_addr(),
        )
        .await;

        // Two clients dialing the *same* charge-point identity path.
        let make_client = || async {
            cs::ClientBuilder::<V1_6>::new(
                std::sync::Arc::new(tokio::sync::RwLock::new(cs::Config {
                    extra_headers: Vec::new(),
                    url: format!("ws://{addr}/ocpp/DUP"),
                    reconnect: true,
                    timeout_ms: 2000,
                    basic_auth: None,
                    tls: Default::default(),
                })),
                ferrowl_ocpp::new_self_signed_cache(),
            )
            .spawn(
                TestCs {
                    remote_start_seen: Arc::new(AtomicBool::new(false)),
                },
                sink(),
                sink(),
            )
            .await
            .expect("client connect")
        };
        let c1 = make_client().await;
        let c2 = make_client().await;

        // Wait for both to register.
        wait_until(
            "two CS connections",
            Duration::from_millis(20),
            Duration::from_secs(10),
            || (server.registry().connection_ids().len() >= 2).then_some(()),
        )
        .await;
        let mut ids = server.registry().connection_ids();
        ids.sort();
        assert_eq!(
            ids.len(),
            2,
            "both duplicate-identity clients registered separately"
        );
        // Ids start at 1 and increase; the two are distinct despite the shared identity.
        assert!(ids[0] < ids[1]);
        assert_eq!(ids[0], csms::ConnectionId(1));
        // The identity is retained as metadata against each id.
        assert_eq!(server.registry().identity(ids[0]).as_deref(), Some("DUP"));
        assert_eq!(server.registry().identity(ids[1]).as_deref(), Some("DUP"));

        c1.terminate().await.expect("terminate c1");
        c2.terminate().await.expect("terminate c2");
        server.terminate().await.expect("server terminate");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-R-052 — a CSMS broadcasts a fire-and-forget Call to every live connection and can disconnect one connection.
/// OC-R-054 — a connection is deregistered from the registry when its connection loop ends.
async fn csms_broadcast_and_disconnect() {
    within(TEST_LIMIT, async {
        use ferrowl_ocpp::csms::Command;

        let seen_a = Arc::new(AtomicBool::new(false));
        let seen_b = Arc::new(AtomicBool::new(false));
        let server = start_server().await;
        let addr = wait_until(
            "CSMS listener bind",
            Duration::from_millis(20),
            Duration::from_secs(10),
            || server.local_addr(),
        )
        .await;

        let mk = |flag: Arc<AtomicBool>| async move {
            cs::ClientBuilder::<V1_6>::new(
                std::sync::Arc::new(tokio::sync::RwLock::new(cs::Config {
                    extra_headers: Vec::new(),
                    url: format!("ws://{addr}/ocpp/CS"),
                    reconnect: true,
                    timeout_ms: 2000,
                    basic_auth: None,
                    tls: Default::default(),
                })),
                ferrowl_ocpp::new_self_signed_cache(),
            )
            .spawn(
                TestCs {
                    remote_start_seen: flag,
                },
                sink(),
                sink(),
            )
            .await
            .expect("client connect")
        };
        let ca = mk(seen_a.clone()).await;
        let cb = mk(seen_b.clone()).await;

        wait_until(
            "two CS connections",
            Duration::from_millis(20),
            Duration::from_secs(10),
            || (server.registry().connection_ids().len() >= 2).then_some(()),
        )
        .await;

        // Broadcast a server-initiated RemoteStartTransaction to every connected CS.
        let remote_start = Action16::RemoteStartTransaction(
            serde_json::from_value(json!({ "idTag": "TAG1" })).unwrap(),
        );
        server
            .send(Command::Broadcast(remote_start))
            .await
            .expect("broadcast");
        sleep(Duration::from_millis(300)).await;
        assert!(seen_a.load(Ordering::SeqCst) && seen_b.load(Ordering::SeqCst));

        // Disconnect one connection; the registry drops it when its loop ends.
        let mut ids = server.registry().connection_ids();
        ids.sort();
        server
            .send(Command::DisconnectConnection(ids[0]))
            .await
            .expect("disconnect");
        wait_until(
            "disconnected connection is deregistered",
            Duration::from_millis(20),
            Duration::from_secs(10),
            || (!server.registry().connection_ids().contains(&ids[0])).then_some(()),
        )
        .await;

        let _ = ca.terminate().await;
        cb.terminate().await.expect("terminate cb");
        server.terminate().await.expect("server terminate");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-R-055 — a command addressing an unknown connection id fails that command alone (an awaited Call is rejected) and the server keeps running.
async fn command_to_unknown_connection_fails_alone() {
    within(TEST_LIMIT, async {
        let server = start_server().await;
        let url = format!(
            "ws://{}/ocpp/CS001",
            wait_until(
                "CSMS listener bind",
                Duration::from_millis(20),
                Duration::from_secs(10),
                || server.local_addr()
            )
            .await
        );
        let client = cs::ClientBuilder::<V1_6>::new(
            std::sync::Arc::new(tokio::sync::RwLock::new(cs::Config {
                extra_headers: Vec::new(),
                url,
                reconnect: true,
                timeout_ms: 2000,
                basic_auth: None,
                tls: Default::default(),
            })),
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(
            TestCs {
                remote_start_seen: Arc::new(AtomicBool::new(false)),
            },
            sink(),
            sink(),
        )
        .await
        .expect("client connect");
        let conn = wait_until(
            "CS connection",
            Duration::from_millis(20),
            Duration::from_secs(10),
            || server.registry().connection_ids().first().copied(),
        )
        .await;

        // An awaited Call to a nonexistent id is rejected, but the server stays up.
        let remote_start = Action16::RemoteStartTransaction(
            serde_json::from_value(json!({ "idTag": "TAG1" })).unwrap(),
        );
        assert!(
            server
                .call(csms::ConnectionId(9999), remote_start.clone())
                .await
                .is_err()
        );

        // The real connection still works after the failed command.
        let resp = server.call(conn, remote_start).await.expect("live call ok");
        assert!(matches!(resp, Response16::RemoteStartTransaction(_)));

        client.terminate().await.expect("terminate");
        server.terminate().await.expect("server terminate");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-R-053 — terminating a CSMS ends the accept loop, so no further connections are accepted.
async fn terminated_csms_stops_accepting() {
    within(TEST_LIMIT, async {
        let server = start_server().await;
        let addr = wait_until(
            "CSMS listener bind",
            Duration::from_millis(20),
            Duration::from_secs(10),
            || server.local_addr(),
        )
        .await;
        server.terminate().await.expect("server terminate");

        // After termination the listener is gone: `spawn` still succeeds (OC-R-048/OC-R-105: the
        // dial moved inside the retried task), but with `reconnect: false` the task ends on that
        // first failed dial and the error surfaces from `join()`.
        sleep(Duration::from_millis(100)).await;
        let mut res = cs::ClientBuilder::<V1_6>::new(
            std::sync::Arc::new(tokio::sync::RwLock::new(cs::Config {
                extra_headers: Vec::new(),
                url: format!("ws://{addr}/ocpp/CS001"),
                reconnect: false,
                timeout_ms: 1000,
                basic_auth: None,
                tls: Default::default(),
            })),
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(
            TestCs {
                remote_start_seen: Arc::new(AtomicBool::new(false)),
            },
            sink(),
            sink(),
        )
        .await
        .expect("spawn always returns Ok; the dial error surfaces from the task");
        assert!(
            res.join().await.is_err(),
            "no connection should be accepted after terminate"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-R-135 — with `reconnect: false`, a CS does not reconnect on its own: once the
/// CSMS drops, the connection stays down and the task ends with the dropped-connection error.
/// (Default-`reconnect` behavior — retrying with backoff — is exercised end-to-end by
/// `ferrowl-ocpp/tests/cs_reconnect.rs`, which can actually bring a target back up on the exact
/// port the CS is dialing; that isn't reliably reproducible here since `start_server` always
/// binds an OS-assigned port that a restarted server can't be pointed back at.)
async fn cs_stays_disconnected_when_reconnect_is_disabled() {
    within(TEST_LIMIT, async {
        let server = start_server().await;
        let addr = wait_until(
            "CSMS listener bind",
            Duration::from_millis(20),
            Duration::from_secs(10),
            || server.local_addr(),
        )
        .await;
        let mut client = cs::ClientBuilder::<V1_6>::new(
            std::sync::Arc::new(tokio::sync::RwLock::new(cs::Config {
                extra_headers: Vec::new(),
                url: format!("ws://{addr}/ocpp/CS001"),
                reconnect: false,
                timeout_ms: 1000,
                basic_auth: None,
                tls: Default::default(),
            })),
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(
            TestCs {
                remote_start_seen: Arc::new(AtomicBool::new(false)),
            },
            sink(),
            sink(),
        )
        .await
        .expect("client connect");

        // Drop the server; with `reconnect: false` the CS task ends instead of retrying.
        server.terminate().await.expect("server terminate");

        assert!(
            client.join().await.is_err(),
            "the task should end with the dropped-connection error, not linger retrying"
        );
    })
    .await;
}

/// A CS handler that records its connect/disconnect lifecycle hooks firing.
#[derive(Clone)]
struct HookCs {
    connected: Arc<AtomicBool>,
    disconnected: Arc<AtomicBool>,
}

impl CsActionHandler<V1_6> for HookCs {
    async fn handle_call(&self, _action: Action16) -> Result<Response16, CallError> {
        Err(CallError::new(CallErrorCode::NotImplemented, "unsupported"))
    }
    async fn on_connected(&self) {
        self.connected.store(true, Ordering::SeqCst);
    }
    async fn on_disconnected(&self) {
        self.disconnected.store(true, Ordering::SeqCst);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-R-023 — a peer's WebSocket close ends the connection: the connection is torn down and the CS's disconnect hook fires.
/// OC-R-046 — the CS exposes connect and disconnect lifecycle hooks (both observed here).
/// OC-R-114 — the dropped-connection reason lands on the status sink, not the log callback.
async fn peer_close_ends_connection_and_fires_disconnect_hook() {
    within(TEST_LIMIT, async {
        let connected = Arc::new(AtomicBool::new(false));
        let disconnected = Arc::new(AtomicBool::new(false));
        let server = start_server().await;
        let url = format!(
            "ws://{}/ocpp/CS001",
            wait_until(
                "CSMS listener bind",
                Duration::from_millis(20),
                Duration::from_secs(10),
                || server.local_addr()
            )
            .await
        );
        let (log, log_lines) = recording_log();
        let (status, status_lines) = recording_log();
        let client = cs::ClientBuilder::<V1_6>::new(
            std::sync::Arc::new(tokio::sync::RwLock::new(cs::Config {
                extra_headers: Vec::new(),
                url,
                reconnect: true,
                timeout_ms: 1000,
                basic_auth: None,
                tls: Default::default(),
            })),
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(
            HookCs {
                connected: connected.clone(),
                disconnected: disconnected.clone(),
            },
            log,
            status,
        )
        .await
        .expect("client connect");

        // The connect hook fired on establishment.
        wait_until(
            "connect hook did not fire",
            Duration::from_millis(20),
            Duration::from_secs(10),
            || connected.load(Ordering::SeqCst).then_some(()),
        )
        .await;

        // The CSMS closes: the connection ends and the disconnect hook fires.
        server.terminate().await.expect("server terminate");
        wait_until(
            "disconnect hook did not fire on peer close",
            Duration::from_millis(20),
            Duration::from_secs(10),
            || disconnected.load(Ordering::SeqCst).then_some(()),
        )
        .await;

        wait_until(
            "a 'Connection dropped.' line on the status sink",
            Duration::from_millis(20),
            Duration::from_secs(10),
            || {
                status_lines
                    .lock()
                    .iter()
                    .any(|(_, l)| l == "Connection dropped.")
                    .then_some(())
            },
        )
        .await;
        assert!(
            !log_lines
                .lock()
                .iter()
                .any(|(_, l)| l == "Connection dropped."),
            "the dropped-connection reason must not land on the message sink, got: {:?}",
            log_lines.lock()
        );

        let _ = client.terminate().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-R-097 — a `ws://` CS endpoint connects in plaintext and ignores any configured TLS material (the scheme is authoritative).
async fn ws_client_ignores_configured_tls_material() {
    within(TEST_LIMIT, async {
        use ferrowl_util::tls::CertVerification;
        use ferrowl_util::tls::ClientTlsPolicy;

        let server = start_server().await; // plain ws:// CSMS
        let url = format!(
            "ws://{}/ocpp/CS001",
            wait_until(
                "CSMS listener bind",
                Duration::from_millis(20),
                Duration::from_secs(10),
                || server.local_addr()
            )
            .await
        );

        // TLS material is configured, but the ws:// scheme means it must be ignored and the connection
        // made in plaintext. If it were honored, a TLS handshake over the plain socket would fail.
        let client = cs::ClientBuilder::<V1_6>::new(
            std::sync::Arc::new(tokio::sync::RwLock::new(cs::Config {
                extra_headers: Vec::new(),
                url,
                reconnect: true,
                timeout_ms: 2000,
                basic_auth: None,
                tls: ClientTlsPolicy::Tls {
                    verification: CertVerification::Skip {},
                },
            })),
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(
            TestCs {
                remote_start_seen: Arc::new(AtomicBool::new(false)),
            },
            sink(),
            sink(),
        )
        .await
        .expect("ws client should connect in plaintext, ignoring TLS material");

        let hb = Action16::Heartbeat(serde_json::from_value(json!({})).unwrap());
        assert!(matches!(
            client.call(hb).await.unwrap(),
            Response16::Heartbeat(_)
        ));

        client.terminate().await.expect("terminate");
        server.terminate().await.expect("server terminate");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// OC-R-195 — non-HTTP bytes to a ws CSMS fail the WebSocket handshake, logged at Error.
async fn it_ws_handshake_failure_logs_error() {
    use tokio::io::AsyncWriteExt;
    let (log, lines) = recording_log();
    let server = csms::ServerBuilder::<V1_6>::new(
        csms::Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            timeout_ms: 2000,
            reconnect: true,
            basic_auth: None,
            tls: Default::default(),
        },
        ferrowl_ocpp::new_self_signed_cache(),
    )
    .spawn(TestCsms, log)
    .await
    .expect("server failed to bind");
    let addr = wait_until(
        "CSMS listener bind",
        Duration::from_millis(20),
        Duration::from_secs(10),
        || server.local_addr(),
    )
    .await;
    let mut raw = tokio::net::TcpStream::connect(addr).await.unwrap();
    raw.write_all(b"not http at all\r\n\r\n").await.unwrap();
    wait_until(
        "handshake failure logged",
        Duration::from_millis(20),
        Duration::from_secs(10),
        || {
            lines
                .lock()
                .iter()
                .any(|(level, l)| {
                    *level == ferrowl_ocpp::Level::Error
                        && l.starts_with("CSMS handshake failed from ")
                })
                .then_some(())
        },
    )
    .await;
    server.terminate().await.expect("server terminate failed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// OC-R-193 — an OCPP-J framing error is logged at Warning.
async fn it_framing_error_logs_warning() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let (log, lines) = recording_log();
    let server = csms::ServerBuilder::<V1_6>::new(
        csms::Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            timeout_ms: 2000,
            reconnect: true,
            basic_auth: None,
            tls: Default::default(),
        },
        ferrowl_ocpp::new_self_signed_cache(),
    )
    .spawn(TestCsms, log)
    .await
    .expect("server failed to bind");
    let addr = wait_until(
        "CSMS listener bind",
        Duration::from_millis(20),
        Duration::from_secs(10),
        || server.local_addr(),
    )
    .await;
    let mut request = format!("ws://{addr}/ocpp/CS001")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", "ocpp1.6".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    ws.send(Message::text("[2, \"bad-1\", \"Heartbeat\"]"))
        .await
        .unwrap();
    wait_until(
        "framing error logged",
        Duration::from_millis(20),
        Duration::from_secs(10),
        || {
            lines
                .lock()
                .iter()
                .any(|(level, l)| {
                    *level == ferrowl_ocpp::Level::Warning && l.starts_with("OCPP-J framing error")
                })
                .then_some(())
        },
    )
    .await;
    server.terminate().await.expect("server terminate failed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// OC-R-190, OC-R-182 — the CSMS logs a station connecting and leaving at Info, naming the
/// station identity from the URL path and the connection id; the CS logs "Connected to CSMS."
async fn it_station_connect_and_disconnect_lines() {
    use ferrowl_ocpp::Level;
    let (csms_log, csms_lines) = recording_log();
    let (cs_status, cs_lines) = recording_log();
    let server = csms::ServerBuilder::<V1_6>::new(
        csms::Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            timeout_ms: 2000,
            reconnect: true,
            basic_auth: None,
            tls: Default::default(),
        },
        ferrowl_ocpp::new_self_signed_cache(),
    )
    .spawn(TestCsms, csms_log)
    .await
    .expect("server failed to bind");
    let addr = wait_until(
        "CSMS listener bind",
        Duration::from_millis(20),
        Duration::from_secs(10),
        || server.local_addr(),
    )
    .await;
    let client = cs::ClientBuilder::<V1_6>::new(
        Arc::new(tokio::sync::RwLock::new(cs::Config {
            extra_headers: Vec::new(),
            url: format!("ws://{addr}/ocpp/CS001"),
            reconnect: false,
            timeout_ms: 2000,
            basic_auth: None,
            tls: Default::default(),
        })),
        ferrowl_ocpp::new_self_signed_cache(),
    )
    .spawn(
        TestCs {
            remote_start_seen: Arc::default(),
        },
        sink(),
        cs_status,
    )
    .await
    .expect("spawn always returns Ok");
    let seen = |lines: &Captured, level: Level, pre: &str| {
        lines
            .lock()
            .iter()
            .any(|(l, s)| *l == level && s.starts_with(pre))
    };
    wait_until(
        "station connected",
        Duration::from_millis(20),
        Duration::from_secs(10),
        || seen(&csms_lines, Level::Info, "Station CS001 connected (conn#").then_some(()),
    )
    .await;
    wait_until(
        "CS connected line",
        Duration::from_millis(20),
        Duration::from_secs(10),
        || seen(&cs_lines, Level::Info, "Connected to CSMS.").then_some(()),
    )
    .await;
    let _ = client.terminate().await;
    wait_until(
        "station disconnected",
        Duration::from_millis(20),
        Duration::from_secs(10),
        || {
            seen(
                &csms_lines,
                Level::Info,
                "Station CS001 disconnected (conn#",
            )
            .then_some(())
        },
    )
    .await;
    server.terminate().await.expect("server terminate failed");
}

/// Records whether any Call arrived.
struct SeenCs {
    called: Arc<AtomicBool>,
}

impl CsActionHandler<V1_6> for SeenCs {
    async fn handle_call(&self, _action: Action16) -> Result<Response16, CallError> {
        self.called.store(true, Ordering::SeqCst);
        Err(CallError::new(CallErrorCode::NotImplemented, "unsupported"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// OC-E-070 — a `ClearChargingProfile` with an unknown purpose is answered with CallError
/// `FormationViolation` and never reaches the handler, so nothing is cleared.
async fn it_unknown_clear_purpose_is_formation_violation() {
    within(TEST_LIMIT, async {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        let guard = ferrowl_test_support::reserve_tcp_port();
        let url = format!("ws://127.0.0.1:{}/ocpp/CS001", guard.port());
        let listener = guard.into_listener();
        listener.set_nonblocking(true).expect("set nonblocking");
        let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");

        let called = Arc::new(AtomicBool::new(false));
        let config = cs::Config {
            extra_headers: Vec::new(),
            url,
            reconnect: true,
            timeout_ms: 2000,
            basic_auth: None,
            tls: Default::default(),
        };
        let builder = cs::ClientBuilder::<V1_6>::new(
            Arc::new(tokio::sync::RwLock::new(config)),
            ferrowl_ocpp::new_self_signed_cache(),
        );
        let client = builder.spawn(
            SeenCs {
                called: called.clone(),
            },
            sink(),
            sink(),
        );
        let csms = async {
            let (stream, _) = listener.accept().await.expect("accept");
            // The client refuses a server that does not echo the subprotocol. The callback's
            // signature is tungstenite's. Remove the allow once its error response is small
            // enough for clippy or is boxed.
            #[allow(clippy::result_large_err)]
            let answer_protocol = |_: &Request, mut response: Response| {
                response
                    .headers_mut()
                    .insert("Sec-WebSocket-Protocol", "ocpp1.6".parse().unwrap());
                Ok(response)
            };
            tokio_tungstenite::accept_hdr_async(stream, answer_protocol)
                .await
                .expect("websocket accept")
        };
        let (client, mut ws) = tokio::join!(client, csms);
        let client = client.expect("client failed to connect");

        ws.send(Message::text(
            "[2, \"p1\", \"ClearChargingProfile\", {\"chargingProfilePurpose\": \"Nonsense\"}]",
        ))
        .await
        .expect("send failed");
        let reply = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("no reply")
            .expect("stream closed")
            .expect("ws error");
        let v: serde_json::Value =
            serde_json::from_str(reply.into_text().unwrap().as_str()).unwrap();
        assert_eq!(v[0], 4, "expected a CallError");
        assert_eq!(v[1], "p1");
        assert_eq!(v[2], "FormationViolation");
        assert!(!called.load(Ordering::SeqCst));

        client.terminate().await.expect("terminate");
    })
    .await;
}
