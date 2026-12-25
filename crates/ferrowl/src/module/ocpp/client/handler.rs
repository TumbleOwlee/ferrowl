//! The inbound (CSMS→CS) handler for the OCPP 2.x charging-station simulator: a single generic
//! [`CsStateHandler`] that owns the version-independent plumbing — recording each Call and reply,
//! tagging them with their connector/EVSE scope, and the pre-dispatch unknown-EVSE guard — and
//! delegates the actual decision logic to `V::respond`.
//!
//! The decision logic itself is **fully typed** and lives per version in each version's `inbound.rs`
//! ([`Inbound`] impl for `V2_0_1` / `V2_1`): it matches the typed action enum, reads typed request
//! fields, and builds typed `rust_ocpp` responses. 2.0.1 and 2.1 answer these Calls identically, so
//! the two impls are near-copies — that duplication is deliberate, the price of never touching an
//! untyped `serde_json::Value` in the response path. (The only JSON here is the encoded action the
//! plumbing inspects generically for the scope/guard, which cannot be typed without a per-action
//! accessor for all ~60 actions.)

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use parking_lot::RwLock;
use serde_json::Value;

use ferrowl_ocpp::cs::{CsActionHandler, FollowUp};
use ferrowl_ocpp::{CallError, CallErrorCode, Version};

use crate::module::ocpp::client::backend::{
    AfterAnswer, Dir, Messages, OcppMessage, OcppSender, push_capped, send_after_answer,
};
use crate::module::ocpp::client::v2_0_1::state::CsState;
use crate::module::ocpp::client::v2_common::{inbound_scope, unknown_evse};
use crate::module::ocpp::client::view::ClientVersion;
use crate::module::ocpp::lock::HasState;
use crate::module::ocpp::wire_log::{encode_action_or_log, encode_response_or_log};

/// Per-version, fully-typed inbound decision logic. Given the shared state, a sender able to
/// dispatch outbound Calls through the same send path the RFID/operator flow uses (OC-R-070), and
/// the typed action, build the typed response (or a [`CallError`]) plus a short human-readable log
/// context. Impl'd in each version's `inbound.rs`; the generic [`CsStateHandler`] owns everything
/// around it.
pub trait Inbound: Version {
    fn respond(
        state: &Arc<RwLock<CsState>>,
        sender: &OcppSender<Self>,
        action: &Self::Action,
        after: &mut Vec<AfterAnswer<Self>>,
    ) -> (Result<Self::Response, CallError>, String)
    where
        Self: Sized;
}

/// Inbound handler for an OCPP 2.x charging station, backed by the shared [`CsState`]. Generic over
/// `V` (unlike most of this module's plumbing) because it holds a version-specific `OcppSender<V>`
/// — a 2.0.1 `ClientView` and a 2.1 `ClientView` each build their own instance via
/// `ClientVersion::handler`, never share one.
pub struct CsStateHandler<V: Version> {
    online: Arc<AtomicBool>,
    messages: Messages,
    state: Arc<RwLock<CsState>>,
    sender: OcppSender<V>,
}

impl<V: Version> CsStateHandler<V> {
    pub fn new(
        online: Arc<AtomicBool>,
        messages: Messages,
        state: Arc<RwLock<CsState>>,
        sender: OcppSender<V>,
    ) -> Self {
        Self {
            online,
            messages,
            state,
            sender,
        }
    }
}

impl<V: Version> HasState for CsStateHandler<V> {
    type State = CsState;

    fn state(&self) -> &Arc<RwLock<CsState>> {
        &self.state
    }
}

impl<V: Inbound + ClientVersion<Cs = CsState>> CsActionHandler<V> for CsStateHandler<V> {
    fn handle_call(
        &self,
        action: V::Action,
    ) -> impl Future<Output = Result<V::Response, CallError>> + Send {
        let answer = self.handle_call_with_follow_up(action);
        async move { answer.await.0 }
    }

    fn handle_call_with_follow_up(
        &self,
        action: V::Action,
    ) -> impl Future<Output = (Result<V::Response, CallError>, Option<FollowUp>)> + Send {
        let name = V::action_name(&action).to_string();
        let request = encode_action_or_log::<V>(&action);
        // Reject Calls targeting an EVSE this station does not have. `with_state` drops the read
        // guard before `respond()` runs (which takes its own write lock) — holding both deadlocks.
        let unknown = self.with_state(|s| unknown_evse(&request, s));
        let mut after = Vec::new();
        let (result, context) = match unknown {
            Some(e) => (
                Err(CallError::new(
                    CallErrorCode::PropertyConstraintViolation,
                    "unknown evseId",
                )),
                format!("unknown evse {e}"),
            ),
            None => V::respond(&self.state, &self.sender, &action, &mut after),
        };
        let reply_payload = match &result {
            Ok(resp) => encode_response_or_log::<V>(resp),
            Err(_) => Value::Null,
        };
        let ok = result.is_ok();
        let scope = inbound_scope(&request);
        let messages = self.messages.clone();
        let follow_up = (!after.is_empty()).then(|| {
            Box::pin(send_after_answer(
                self.sender.clone(),
                self.state.clone(),
                after,
            )) as FollowUp
        });
        async move {
            let mut guard = messages.write().await;
            push_capped(
                &mut guard,
                OcppMessage::new_scoped(
                    scope,
                    Dir::In,
                    name.clone(),
                    request,
                    None,
                    "inbound call",
                ),
            );
            push_capped(
                &mut guard,
                OcppMessage::new_scoped(scope, Dir::Out, name, reply_payload, Some(ok), context),
            );
            drop(guard);
            (result, follow_up)
        }
    }

    fn on_connected(&self) -> impl Future<Output = ()> + Send {
        let online = self.online.clone();
        let state = self.state.clone();
        async move {
            state.write().registration.connected(Instant::now());
            online.store(true, Ordering::Relaxed);
        }
    }

    fn on_disconnected(&self) -> impl Future<Output = ()> + Send {
        let online = self.online.clone();
        let state = self.state.clone();
        async move {
            online.store(false, Ordering::Relaxed);
            state.write().registration.disconnected();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::ocpp::client::backend::OcppMessage;
    use crate::module::ocpp::client::backend::testing::{Calls, Fault, start_csms};
    use crate::module::ocpp::client::charging::{
        Assignment, ChargingProfile, ConnectorLimits, Limit, ProfileStore,
    };
    use crate::module::ocpp::client::trigger::TriggeredMessage;
    use crate::module::ocpp::client::v2_0_1::state::{ChargingState, CsState};
    use crate::module::ocpp::client::v2_common::{rollback_tx, start_event};
    use crate::module::ocpp::client::view::ClientVersion;
    use crate::module::ocpp::scope::Scope;
    use ferrowl_ocpp::v2_1::enumerations::charging_profile_purpose::ChargingProfilePurposeEnumType;
    use ferrowl_ocpp::v2_1::enumerations::charging_rate_unit::ChargingRateUnitEnumType;
    use ferrowl_ocpp::{V2_0_1, V2_1, Version};
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use ferrowl_test_support::wait_until;
    use parking_lot::RwLock;

    /// No-op log sink for the CSMS side of a real loopback test.
    fn sink() -> impl ferrowl_ocpp::LogFn + Clone {
        |_level: ferrowl_ocpp::Level, _s: String| async move {}
    }

    /// Connect a real `OcppClient<V>` to the CSMS bound at `server`, backed by `state`, waiting for
    /// it to come online. The handler's `sender` is captured before `start()`.
    async fn connected_client<V: Inbound + ClientVersion<Cs = CsState>>(
        server: &ferrowl_ocpp::csms::Server<V>,
        version: crate::module::ocpp::config::session::OcppVersion,
        state: Arc<RwLock<CsState>>,
    ) -> crate::module::ocpp::client::backend::OcppClient<V> {
        use crate::module::ocpp::client::backend::OcppClient;
        use crate::module::ocpp::config::device::OcppDeviceConfig;
        use crate::module::ocpp::config::session::{OcppProtocol, OcppRole, OcppSpec};

        let addr = wait_until(
            "CSMS listener bind",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.local_addr(),
        )
        .await;
        let spec = OcppSpec {
            name: "cs".into(),
            version,
            role: OcppRole::Client,
            protocol: OcppProtocol::Ws,
            ip: "127.0.0.1".into(),
            port: addr.port(),
            path: String::new(),
            timeout_ms: None,
            reconnect: None,
            auto_boot: None,
            security: Default::default(),
        };
        let device = OcppDeviceConfig::default();
        let log: crate::module::view::SharedLog =
            Arc::new(tokio::sync::RwLock::new(crate::app::LogRing::init()));
        let mut client = OcppClient::<V>::new();
        let sender = client.sender();
        let handler = CsStateHandler::new(
            client.online_handle(),
            client.messages_handle(),
            state,
            sender,
        );
        client
            .start(&spec, &device, &log, handler)
            .await
            .expect("client failed to connect");
        wait_until(
            "client comes online",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || client.is_online().then_some(()),
        )
        .await;
        client
    }

    fn handler_with<V: Version>(state: CsState) -> CsStateHandler<V> {
        handler_with_state(Arc::new(RwLock::new(state)))
    }

    /// A `CsStateHandler` sharing `state` with the caller (a `RequestStopTransaction` drive
    /// doesn't need a live sender — it's a synchronous state mutation, unlike
    /// `RequestStartTransaction`).
    fn handler_with_state<V: Version>(state: Arc<RwLock<CsState>>) -> CsStateHandler<V> {
        let messages = Arc::new(tokio::sync::RwLock::new(Vec::<OcppMessage>::new()));
        CsStateHandler::new(
            Arc::new(AtomicBool::new(false)),
            messages.clone(),
            state,
            OcppSender::<V>::detached(messages),
        )
    }

    fn two_evses() -> CsState {
        let mut s = CsState::default();
        s.connectors.clear();
        s.add_connector(1, 1);
        s.add_connector(2, 2);
        s
    }

    fn id_token(tag: &str) -> serde_json::Value {
        json!({ "idToken": tag, "type": "ISO14443" })
    }

    /// Build an action for version `V`, drive it through `respond`, and assert it was accepted.
    fn drive<V: Inbound>(h: &CsStateHandler<V>, name: &str, payload: serde_json::Value) {
        let action = V::decode_call(name, payload).expect("action decodes");
        assert!(
            V::respond(&h.state, &h.sender, &action, &mut Vec::new())
                .0
                .is_ok(),
            "{name} rejected"
        );
    }

    /// Drive an action through `respond` and return its encoded response JSON plus the log context.
    fn responded<V: Inbound>(
        h: &CsStateHandler<V>,
        name: &str,
        payload: serde_json::Value,
    ) -> (serde_json::Value, String) {
        let action = V::decode_call(name, payload).expect("action decodes");
        let (resp, ctx) = V::respond(&h.state, &h.sender, &action, &mut Vec::new());
        (
            V::encode_response(&resp.expect("accepted")).expect("encodes"),
            ctx,
        )
    }

    #[test]
    /// OC-R-063 — an inbound Call naming an EVSE this CS does not have is rejected with PropertyConstraintViolation.
    fn ut_unknown_evse_rejected() {
        let mut s = CsState::default();
        s.connectors.clear();
        s.add_connector(1, 1);
        // A present EVSE (nested or top-level), the CS component (0) and CS-level Calls are accepted.
        assert_eq!(unknown_evse(&json!({ "evseId": 1 }), &s), None);
        assert_eq!(unknown_evse(&json!({ "evse": { "id": 1 } }), &s), None);
        assert_eq!(unknown_evse(&json!({ "evseId": 0 }), &s), None);
        assert_eq!(unknown_evse(&json!({}), &s), None);
        // An unknown EVSE id is reported for rejection.
        assert_eq!(unknown_evse(&json!({ "evseId": 9 }), &s), Some(9));
    }

    #[test]
    /// OC-R-078 — an inbound Call is tagged with the connector/EVSE scope it belongs to for recording.
    fn ut_inbound_scope_keyed_by_evse_only() {
        // A nested connectorId is ignored: the scope is keyed by EVSE id with connector `None`.
        assert_eq!(
            inbound_scope(&json!({ "evse": { "id": 2, "connectorId": 5 } })),
            Scope::evse(2, None)
        );
        assert_eq!(inbound_scope(&json!({ "evseId": 3 })), Scope::evse(3, None));
        assert_eq!(inbound_scope(&json!({})), Scope::CS);
    }

    #[test]
    fn ut_write_arm_action_does_not_deadlock() {
        use std::sync::mpsc;
        use std::time::Duration;

        // Reset hits the `None` (accept) arm and takes a write lock in `respond()`. If the inbound
        // read guard is still held there, the std RwLock self-deadlocks. Run on a thread and bound
        // the wait so a regression fails the test instead of hanging CI.
        let handler = handler_with(CsState::default());
        let action = V2_0_1::default_action("Reset").expect("Reset is a known action");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            // Building the response is the synchronous part that deadlocked; dropping the future is fine.
            drop(CsActionHandler::<V2_0_1>::handle_call(&handler, action));
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(Duration::from_secs(5)).is_ok(),
            "handle_call deadlocked on a write-arm inbound action"
        );
    }

    #[test]
    /// OC-R-069 — a reservation is recorded at the EVSE level the request targets.
    fn ut_reserve_now_targets_evse_not_cs() {
        let h = handler_with(two_evses());
        drive::<V2_0_1>(
            &h,
            "ReserveNow",
            json!({ "id": 42, "expiryDateTime": "2030-01-01T00:00:00Z",
                    "idToken": id_token("TAG1"), "evseId": 2 }),
        );
        let st = h.state.read();
        let c = st.connector_by_evse(2).unwrap();
        assert_eq!(c.reserved_rfid.as_deref(), Some("TAG1"));
        assert_eq!(c.reservation_id, Some(42));
        assert!(st.reserved_rfid.is_none());
        assert!(st.connector_by_evse(1).unwrap().reserved_rfid.is_none());
    }

    #[test]
    /// OC-R-069 — a reservation with no EVSE is recorded at the charge-point level.
    fn ut_reserve_now_without_evse_is_cs_level() {
        let h = handler_with(two_evses());
        drive::<V2_0_1>(
            &h,
            "ReserveNow",
            json!({ "id": 1, "expiryDateTime": "2030-01-01T00:00:00Z",
                    "idToken": id_token("STN") }),
        );
        let st = h.state.read();
        assert_eq!(st.reserved_rfid.as_deref(), Some("STN"));
        assert_eq!(st.reservation_id, Some(1));
        assert!(st.connector_by_evse(1).unwrap().reserved_rfid.is_none());
    }

    #[test]
    /// OC-R-069 — a cancellation carrying the same reservation id clears the reservation at whichever level holds it.
    fn ut_cancel_reservation_clears_matching_evse() {
        let h = handler_with(two_evses());
        drive::<V2_0_1>(
            &h,
            "ReserveNow",
            json!({ "id": 9, "expiryDateTime": "2030-01-01T00:00:00Z",
                    "idToken": id_token("T"), "evseId": 2 }),
        );
        drive::<V2_0_1>(&h, "CancelReservation", json!({ "reservationId": 9 }));
        let st = h.state.read();
        let c = st.connector_by_evse(2).unwrap();
        assert!(c.reserved_rfid.is_none());
        assert!(c.reservation_id.is_none());
    }

    #[test]
    /// OC-R-063 — an absent EVSE id means the charge point itself, so ChangeAvailability targets every connector.
    fn ut_change_availability_status_and_absent_evse_targets_all() {
        let h = handler_with(two_evses());
        drive::<V2_0_1>(
            &h,
            "ChangeAvailability",
            json!({ "operationalStatus": "Inoperative", "evse": { "id": 2 } }),
        );
        assert_eq!(
            h.state.read().connector_by_evse(2).unwrap().status,
            "Unavailable"
        );
        drive::<V2_0_1>(
            &h,
            "ChangeAvailability",
            json!({ "operationalStatus": "Operative" }),
        );
        let st = h.state.read();
        assert!(st.connectors.iter().all(|c| c.status == "Available"));
    }

    // --- OC-R-070 / OC-R-122: 2.0.1 remote-start is visible to the CSMS -----------------------
    //
    // A real websocket loopback, mirroring the 1.6 tests: the CSMS side sends the inbound
    // `RequestStartTransaction` Call and records every Call it receives back from the CS in
    // order, notifying once it has seen `StatusNotification`.

    /// CSMS handler answering `TransactionEvent`/`StatusNotification` (2.0.1), recording the
    /// ordered list of Call names it receives into `calls` and notifying `notify` once it sees
    /// `StatusNotification`.
    struct RecordingCsms201 {
        calls: Arc<parking_lot::Mutex<Vec<String>>>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl ferrowl_ocpp::csms::CsmsActionHandler<V2_0_1> for RecordingCsms201 {
        async fn handle_call(
            &self,
            _conn: ferrowl_ocpp::csms::ConnectionId,
            action: ferrowl_ocpp::Action201,
        ) -> Result<ferrowl_ocpp::Response201, CallError> {
            use ferrowl_ocpp::{Action201, Response201};
            let name = match &action {
                Action201::TransactionEvent(_) => "TransactionEvent",
                Action201::StatusNotification(_) => "StatusNotification",
                _ => "Other",
            };
            self.calls.lock().push(name.to_string());
            if name == "StatusNotification" {
                self.notify.notify_one();
            }
            match action {
                Action201::TransactionEvent(_) => Ok(Response201::TransactionEvent(
                    serde_json::from_value(json!({})).unwrap(),
                )),
                Action201::StatusNotification(_) => Ok(Response201::StatusNotification(
                    serde_json::from_value(json!({})).unwrap(),
                )),
                _ => Err(CallError::new(CallErrorCode::NotImplemented, "unsupported")),
            }
        }
    }

    /// Spawn a 2.0.1 CSMS server on an OS-assigned port, recording Calls into `calls`/`notify`.
    async fn start_server_201(
        calls: Arc<parking_lot::Mutex<Vec<String>>>,
        notify: Arc<tokio::sync::Notify>,
    ) -> ferrowl_ocpp::csms::Server<V2_0_1> {
        ferrowl_ocpp::csms::ServerBuilder::<V2_0_1>::new(
            ferrowl_ocpp::csms::Config {
                host: "127.0.0.1".to_owned(),
                port: 0,
                timeout_ms: 2000,
                reconnect: true,
                basic_auth: None,
                tls: Default::default(),
            },
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(RecordingCsms201 { calls, notify }, sink())
        .await
        .expect("server failed to bind")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-070 — a remote start mints a transaction id and sends a real `TransactionEvent(Started)`
    /// to the CSMS (not just a local state mutation).
    /// OC-R-122 — the `TransactionEvent` is followed by a coupled `StatusNotification`.
    /// The connector status is `"Occupied"`; `ConnectorStatusEnumType` has no `"Charging"`
    /// variant.
    /// OC-R-136 — a remote stop clears the transaction and returns the connector to available.
    async fn ut_request_start_then_stop_transaction() {
        let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let server = start_server_201(calls.clone(), notify.clone()).await;
        let state = Arc::new(RwLock::new(two_evses()));
        let mut client = connected_client(
            &server,
            crate::module::ocpp::config::session::OcppVersion::V2_0_1,
            state.clone(),
        )
        .await;

        let conn = wait_until(
            "CS connection",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.registry().connection_ids().first().copied(),
        )
        .await;
        let remote_start = ferrowl_ocpp::Action201::RequestStartTransaction(Box::new(
            serde_json::from_value(
                json!({ "remoteStartId": 5, "idToken": id_token("T"), "evseId": 1 }),
            )
            .unwrap(),
        ));
        let resp = server
            .call(conn, remote_start)
            .await
            .expect("remote start call failed");
        assert!(matches!(
            resp,
            ferrowl_ocpp::Response201::RequestStartTransaction(_)
        ));

        tokio::time::timeout(std::time::Duration::from_secs(5), notify.notified())
            .await
            .expect("StatusNotification never sent");
        assert_eq!(
            *calls.lock(),
            vec![
                "TransactionEvent".to_string(),
                "StatusNotification".to_string()
            ],
        );
        let tx = {
            let st = state.read();
            let c = st.connector_by_evse(1).unwrap();
            assert_eq!(c.status, "Occupied");
            c.transaction_id.clone().expect("transaction assigned")
        };

        drive(
            &handler_with_state::<V2_0_1>(state.clone()),
            "RequestStopTransaction",
            json!({ "transactionId": tx }),
        );
        {
            let st = state.read();
            let c = st.connector_by_evse(1).unwrap();
            assert!(c.transaction_id.is_none());
            assert_eq!(c.status, "Available");
        }

        client.stop().await.expect("client stop");
        server.terminate().await.expect("server terminate");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-070 — a remote start with no `evseId` targets the first connector.
    async fn ut_request_start_with_no_target_uses_first_connector() {
        let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let server = start_server_201(calls.clone(), notify.clone()).await;
        let state = Arc::new(RwLock::new(two_evses()));
        let mut client = connected_client(
            &server,
            crate::module::ocpp::config::session::OcppVersion::V2_0_1,
            state.clone(),
        )
        .await;

        let conn = wait_until(
            "CS connection",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.registry().connection_ids().first().copied(),
        )
        .await;
        let remote_start = ferrowl_ocpp::Action201::RequestStartTransaction(Box::new(
            serde_json::from_value(json!({ "remoteStartId": 5, "idToken": id_token("T") }))
                .unwrap(),
        ));
        let resp = server
            .call(conn, remote_start)
            .await
            .expect("remote start call failed");
        assert!(matches!(
            resp,
            ferrowl_ocpp::Response201::RequestStartTransaction(_)
        ));

        tokio::time::timeout(std::time::Duration::from_secs(5), notify.notified())
            .await
            .expect("StatusNotification never sent");
        {
            let st = state.read();
            assert_eq!(st.connector_by_evse(1).unwrap().status, "Occupied");
            assert!(st.connector_by_evse(1).unwrap().transaction_id.is_some());
            assert_eq!(st.connector_by_evse(2).unwrap().status, "Available");
        }

        client.stop().await.expect("client stop");
        server.terminate().await.expect("server terminate");
    }

    /// CSMS handler that rejects `TransactionEvent` (simulating a send failure), recording it and
    /// notifying immediately.
    struct FailingStartCsms201 {
        calls: Arc<parking_lot::Mutex<Vec<String>>>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl ferrowl_ocpp::csms::CsmsActionHandler<V2_0_1> for FailingStartCsms201 {
        async fn handle_call(
            &self,
            _conn: ferrowl_ocpp::csms::ConnectionId,
            action: ferrowl_ocpp::Action201,
        ) -> Result<ferrowl_ocpp::Response201, CallError> {
            if let ferrowl_ocpp::Action201::TransactionEvent(_) = &action {
                self.calls.lock().push("TransactionEvent".to_string());
                self.notify.notify_one();
            }
            Err(CallError::new(CallErrorCode::InternalError, "refused"))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-070 — when the CSMS rejects the resulting `TransactionEvent`, the optimistic
    /// `started_tx` state is rolled back (2.0.1 sets `status`/`transaction_id` eagerly in
    /// `start_event`, unlike 1.6 — this is the version where `rollback_tx` actually has work to
    /// undo).
    async fn ut_request_start_send_failure_does_not_leave_stale_transaction() {
        let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let server = ferrowl_ocpp::csms::ServerBuilder::<V2_0_1>::new(
            ferrowl_ocpp::csms::Config {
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
            FailingStartCsms201 {
                calls: calls.clone(),
                notify: notify.clone(),
            },
            sink(),
        )
        .await
        .expect("server failed to bind");
        let state = Arc::new(RwLock::new(two_evses()));
        let mut client = connected_client(
            &server,
            crate::module::ocpp::config::session::OcppVersion::V2_0_1,
            state.clone(),
        )
        .await;

        let conn = wait_until(
            "CS connection",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.registry().connection_ids().first().copied(),
        )
        .await;
        let remote_start = ferrowl_ocpp::Action201::RequestStartTransaction(Box::new(
            serde_json::from_value(
                json!({ "remoteStartId": 5, "idToken": id_token("T"), "evseId": 1 }),
            )
            .unwrap(),
        ));
        let resp = server
            .call(conn, remote_start)
            .await
            .expect("remote start call failed");
        assert!(matches!(
            resp,
            ferrowl_ocpp::Response201::RequestStartTransaction(_)
        ));

        tokio::time::timeout(std::time::Duration::from_secs(5), notify.notified())
            .await
            .expect("TransactionEvent attempt never observed");
        assert_eq!(*calls.lock(), vec!["TransactionEvent".to_string()]);

        // Give the failed send's rollback a moment to run before asserting it undid the
        // optimistic state.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        {
            let st = state.read();
            let c = st.connector_by_evse(1).unwrap();
            assert!(c.transaction_id.is_none());
            assert_eq!(c.status, "Available");
        }

        client.stop().await.expect("client stop");
        server.terminate().await.expect("server terminate");
    }

    #[test]
    /// OC-R-068, OC-E-071 — clearing charging profiles without a criterion removes them all.
    fn ut_clear_profile_and_unlock_by_evse() {
        let mut s = two_evses();
        s.connector_mut_by_evse(1).unwrap().status = "Unavailable".to_string();
        let h = handler_with::<V2_0_1>(s);
        install(&h, set_profile(1, 1, "TxDefaultProfile", 0, 16.0));
        assert_eq!(limits(&h, 1).default, amps(16.0));
        drive::<V2_0_1>(&h, "ClearChargingProfile", json!({}));
        assert_eq!(h.state.read().profiles, ProfileStore::default());
        drive::<V2_0_1>(
            &h,
            "UnlockConnector",
            json!({ "evseId": 1, "connectorId": 1 }),
        );
        assert_eq!(
            h.state.read().connector_by_evse(1).unwrap().status,
            "Available"
        );
    }

    #[test]
    /// OC-R-065 — a configuration read answers known keys and flags unknown ones from the key store.
    fn ut_get_variables_reports_known_and_unknown() {
        let h = handler_with(CsState::default());
        let (json, _) = responded::<V2_0_1>(
            &h,
            "GetVariables",
            json!({
                "getVariableData": [
                    { "attributeType": "Actual", "component": { "name": "OCPPCommCtrlr" }, "variable": { "name": "OCPPCommCtrlr.HeartbeatInterval" } },
                    { "component": { "name": "X" }, "variable": { "name": "NoSuchKey" } },
                ]
            }),
        );
        let results = json["getVariableResult"].as_array().unwrap();
        assert_eq!(results[0]["attributeStatus"], "Accepted");
        // A known key returns its stored value with the requested attributeType echoed back.
        assert_eq!(results[0]["attributeValue"], "300");
        assert_eq!(results[0]["attributeType"], "Actual");
        assert_eq!(results[1]["attributeStatus"], "UnknownVariable");
        // An unknown key carries no value.
        assert!(results[1].get("attributeValue").is_none());
    }

    #[test]
    /// OC-R-066 — a configuration write updates a writable key, rejects a read-only key, and creates
    /// an unknown key.
    fn ut_set_variables_update_reject_and_create() {
        let h = handler_with(CsState::default());
        let (json, _) = responded::<V2_0_1>(
            &h,
            "SetVariables",
            json!({
                "setVariableData": [
                    { "attributeValue": "77", "component": { "name": "c" }, "variable": { "name": "OCPPCommCtrlr.HeartbeatInterval" } },
                    { "attributeValue": "x", "component": { "name": "c" }, "variable": { "name": "EVSE.AvailabilityState" } },
                    { "attributeValue": "v", "component": { "name": "c" }, "variable": { "name": "BrandNewKey" } },
                ]
            }),
        );
        let r = json["setVariableResult"].as_array().unwrap();
        assert_eq!(r[0]["attributeStatus"], "Accepted");
        assert_eq!(r[1]["attributeStatus"], "Rejected"); // read-only
        assert_eq!(r[2]["attributeStatus"], "Accepted"); // created
        assert!(h.state.read().config.iter().any(|c| c.key == "BrandNewKey"));
    }

    #[test]
    /// OC-R-071 — a reset returns every connector to available, clears its transaction, and zeros
    /// session energy.
    fn ut_reset_returns_all_connectors_available() {
        let mut s = two_evses();
        s.connectors[0].status = "Charging".to_string();
        s.connectors[0].transaction_id = Some("tx".into());
        s.connectors[0].session_energy = 5.0;
        let h = handler_with(s);
        responded::<V2_0_1>(&h, "Reset", json!({ "type": "Immediate" }));
        let st = h.state.read();
        assert!(st.connectors.iter().all(|c| c.status == "Available"));
        assert!(st.connectors.iter().all(|c| c.transaction_id.is_none()));
        assert_eq!(st.connectors[0].session_energy, 0.0);
    }

    #[test]
    /// OC-R-208 — a reset sets every connector's charging state to `Idle`.
    fn ut_reset_sets_every_charging_state_idle() {
        let mut s = two_evses();
        s.connectors[0].charging_state = ChargingState::Charging;
        s.connectors[1].charging_state = ChargingState::SuspendedEV;
        let h = handler_with(s);
        responded::<V2_0_1>(&h, "Reset", json!({ "type": "Immediate" }));
        let st = h.state.read();
        assert!(
            st.connectors
                .iter()
                .all(|c| c.charging_state == ChargingState::Idle)
        );
    }

    #[test]
    /// OC-R-208 — the 2.1 binding's reset sets every connector's charging state to `Idle`.
    fn ut_v21_reset_sets_every_charging_state_idle() {
        let mut s = two_evses();
        s.connectors[0].charging_state = ChargingState::Charging;
        s.connectors[1].charging_state = ChargingState::SuspendedEV;
        let h = handler_with(s);
        responded::<V2_1>(&h, "Reset", json!({ "type": "Immediate" }));
        let st = h.state.read();
        assert!(
            st.connectors
                .iter()
                .all(|c| c.charging_state == ChargingState::Idle)
        );
    }

    #[test]
    /// OC-R-205 — a remote stop sets the stopped connector's charging state to `Idle` and leaves the others.
    fn ut_remote_stop_sets_charging_state_idle() {
        let mut s = two_evses();
        s.connectors[0].transaction_id = Some("tx-1".into());
        s.connectors[0].charging_state = ChargingState::Charging;
        s.connectors[1].charging_state = ChargingState::Charging;
        let state = Arc::new(RwLock::new(s));
        drive(
            &handler_with_state::<V2_0_1>(state.clone()),
            "RequestStopTransaction",
            json!({ "transactionId": "tx-1" }),
        );
        let st = state.read();
        assert_eq!(st.connectors[0].charging_state, ChargingState::Idle);
        assert_eq!(st.connectors[1].charging_state, ChargingState::Charging);
    }

    #[test]
    /// OC-R-205 — the 2.1 binding's remote stop sets the stopped connector's charging state to `Idle`.
    fn ut_v21_remote_stop_sets_charging_state_idle() {
        let mut s = two_evses();
        s.connectors[0].transaction_id = Some("tx-1".into());
        s.connectors[0].charging_state = ChargingState::Charging;
        s.connectors[1].charging_state = ChargingState::Charging;
        let state = Arc::new(RwLock::new(s));
        drive(
            &handler_with_state::<V2_1>(state.clone()),
            "RequestStopTransaction",
            json!({ "transactionId": "tx-1" }),
        );
        let st = state.read();
        assert_eq!(st.connectors[0].charging_state, ChargingState::Idle);
        assert_eq!(st.connectors[1].charging_state, ChargingState::Charging);
    }

    #[test]
    /// OC-R-067 — a charging profile whose stack level exceeds the configured max is rejected.
    fn ut_set_charging_profile_rejects_excess_stack_level() {
        let h = handler_with(two_evses()); // default ChargeProfileMaxStackLevel = 10
        let (json, ctx) = responded::<V2_0_1>(
            &h,
            "SetChargingProfile",
            json!({
                "evseId": 1,
                "chargingProfile": {
                    "id": 1, "stackLevel": 99, "chargingProfilePurpose": "TxProfile",
                    "chargingProfileKind": "Absolute",
                    "chargingSchedule": [{ "id": 1, "chargingRateUnit": "A",
                        "chargingSchedulePeriod": [{ "startPeriod": 0, "limit": 16.0 }] }]
                }
            }),
        );
        assert_eq!(json["status"], "Rejected");
        assert!(ctx.contains("stackLevel"));
    }

    #[test]
    /// OC-R-254 — each limit of a connector comes from the profile of its purpose.
    fn ut_set_charging_profile_applies_by_purpose() {
        fn check<V: Inbound>() {
            let h = handler_with::<V>(live_two_evses());
            install(&h, set_profile(1, 1, "TxProfile", 0, 16.0));
            install(&h, set_profile(2, 1, "TxDefaultProfile", 1, 12.0));
            install(&h, set_profile(3, 1, "ChargingStationMaxProfile", 0, 32.0));
            install(
                &h,
                set_profile(4, 1, "ChargingStationExternalConstraints", 0, 25.0),
            );
            let got = limits(&h, 1);
            assert_eq!(got.tx, amps(16.0));
            assert_eq!(got.default, amps(12.0));
            assert_eq!(got.max, amps(32.0));
            assert_eq!(got.external, amps(25.0));
        }
        check::<V2_0_1>();
        check::<V2_1>();
    }

    /// A SetChargingProfile wire payload with a limit in A, valid for both 2.x versions.
    fn set_profile(id: i64, evse: i64, purpose: &str, stack: i64, limit: f64) -> serde_json::Value {
        json!({
            "evseId": evse,
            "chargingProfile": {
                "id": id,
                "stackLevel": stack,
                "chargingProfilePurpose": purpose,
                "chargingProfileKind": "Absolute",
                "chargingSchedule": [{
                    "id": 1,
                    "chargingRateUnit": "A",
                    "chargingSchedulePeriod": [{ "startPeriod": 0, "limit": limit }],
                }],
            },
        })
    }

    /// `payload` with a fixed `startSchedule`, so that two installations store the same profile.
    fn dated(mut payload: serde_json::Value) -> serde_json::Value {
        payload["chargingProfile"]["chargingSchedule"][0]["startSchedule"] =
            json!("2020-01-01T00:00:00Z");
        payload
    }

    /// `two_evses` with transaction `tx-1` on EVSE 1.
    fn live_two_evses() -> CsState {
        let mut s = two_evses();
        s.connector_mut_by_evse(1).unwrap().transaction_id = Some("tx-1".into());
        s
    }

    /// The store that accepting exactly these payloads gives.
    fn store_of<V: Inbound>(payloads: &[serde_json::Value]) -> ProfileStore {
        let h = handler_with::<V>(live_two_evses());
        for payload in payloads {
            install(&h, payload.clone());
        }
        let store = h.state.read().profiles.clone();
        store
    }

    fn status<V: Inbound>(
        h: &CsStateHandler<V>,
        name: &str,
        payload: serde_json::Value,
    ) -> serde_json::Value {
        responded::<V>(h, name, payload).0["status"].clone()
    }

    fn install<V: Inbound>(h: &CsStateHandler<V>, payload: serde_json::Value) {
        assert_eq!(status(h, "SetChargingProfile", payload), "Accepted");
    }

    fn clear<V: Inbound>(h: &CsStateHandler<V>, payload: serde_json::Value) -> serde_json::Value {
        status(h, "ClearChargingProfile", payload)
    }

    fn now_ms() -> i64 {
        crate::time::now_unix_ms() as i64
    }

    fn limits<V: Version>(h: &CsStateHandler<V>, evse: i64) -> ConnectorLimits {
        let st = h.state.read();
        st.limits(
            st.connector_by_evse(evse).expect("connector exists"),
            now_ms(),
        )
    }

    fn amps(value: f64) -> Option<Limit> {
        Some(Limit {
            value,
            unit: ChargingRateUnitEnumType::A,
        })
    }

    #[test]
    /// OC-R-256 — a profile for an EVSE applies to each of its connectors and to no other EVSE.
    fn ut_profile_for_evse_applies_to_all_its_connectors() {
        fn check<V: Inbound>() {
            let mut s = two_evses();
            s.connectors.clear();
            s.add_connector(1, 1);
            s.add_connector(1, 2);
            s.add_connector(2, 3);
            let h = handler_with::<V>(s);
            install(&h, set_profile(1, 1, "TxDefaultProfile", 0, 16.0));
            let st = h.state.read();
            let got: Vec<_> = st
                .connectors
                .iter()
                .map(|c| st.limits(c, now_ms()).default)
                .collect();
            assert_eq!(got, [amps(16.0), amps(16.0), None]);
        }
        check::<V2_0_1>();
        check::<V2_1>();
    }

    #[test]
    /// OC-E-136 — `PriorityCharging` and `LocalGeneration` are stored but shown in no limit.
    fn ut_v21_other_purposes_are_stored_but_not_shown() {
        for purpose in ["PriorityCharging", "LocalGeneration"] {
            let h = handler_with::<V2_1>(two_evses());
            install(&h, set_profile(1, 1, purpose, 0, 16.0));
            assert_ne!(h.state.read().profiles, ProfileStore::default());
            assert_eq!(limits(&h, 1), ConnectorLimits::default());
        }
    }

    #[test]
    /// OC-E-140 — a `TxProfile` for a start the CSMS has not confirmed is accepted and goes when
    /// the start fails.
    fn ut_tx_profile_before_confirmed_start() {
        fn check<V: Inbound>() {
            let h = handler_with::<V>(two_evses());
            let scope = Scope::evse(1, None);
            let event = start_event(&mut h.state.write(), scope);
            let tx = event["transactionInfo"]["transactionId"]
                .as_str()
                .expect("started")
                .to_string();
            install(&h, set_profile(1, 1, "TxProfile", 0, 16.0));
            assert_eq!(limits(&h, 1).tx, amps(16.0));
            rollback_tx(&mut h.state.write(), scope, Some(&tx));
            assert_eq!(h.state.read().profiles, ProfileStore::default());
        }
        check::<V2_0_1>();
        check::<V2_1>();
    }

    #[test]
    /// OC-R-255 — a maximum profile for EVSE 0 shows on every connector.
    fn ut_scenario_profile_for_the_whole_station() {
        fn check<V: Inbound>() {
            let h = handler_with::<V>(two_evses());
            install(&h, set_profile(1, 0, "ChargingStationMaxProfile", 0, 10.0));
            assert_eq!(limits(&h, 1).max, amps(10.0));
            assert_eq!(limits(&h, 2).max, amps(10.0));
        }
        check::<V2_0_1>();
        check::<V2_1>();
    }

    #[test]
    /// OC-R-072, OC-R-258, OC-R-259 — the effective limit is the `TxProfile` one during the
    /// transaction and the default one after it.
    fn ut_scenario_effective_limit_follows_the_transaction() {
        fn check<V: Inbound>() {
            let h = handler_with::<V>(live_two_evses());
            install(&h, set_profile(1, 1, "TxDefaultProfile", 0, 6.0));
            install(&h, set_profile(2, 1, "TxProfile", 0, 16.0));
            install(&h, set_profile(3, 1, "ChargingStationMaxProfile", 0, 20.0));
            assert_eq!(limits(&h, 1).effective, amps(16.0));
            drive::<V>(
                &h,
                "RequestStopTransaction",
                json!({ "transactionId": "tx-1" }),
            );
            let got = limits(&h, 1);
            assert_eq!(got.effective, amps(6.0));
            assert_eq!(got.tx, None);
            assert_eq!(got.default, amps(6.0));
            assert_eq!(got.max, amps(20.0));
        }
        check::<V2_0_1>();
        check::<V2_1>();
    }

    #[test]
    /// OC-R-250 — every field of an accepted profile is stored, the time of receipt as the start
    /// when `startSchedule` is absent.
    fn ut_set_charging_profile_stores_every_field() {
        fn check<V: Inbound>() {
            let mut payload = set_profile(7, 2, "TxDefaultProfile", 2, 16.5);
            let profile = &mut payload["chargingProfile"];
            profile["validFrom"] = json!("2030-01-01T00:00:00Z");
            profile["validTo"] = json!("2031-01-01T00:00:00Z");
            profile["chargingSchedule"][0]["duration"] = json!(60);
            profile["chargingSchedule"][0]["chargingRateUnit"] = json!("W");
            let expected = |start_ms| {
                let mut store = ProfileStore::default();
                store.install(ChargingProfile {
                    id: 7,
                    assignment: Assignment::General {
                        purpose: ChargingProfilePurposeEnumType::TxDefaultProfile,
                        id: 2,
                    },
                    stack_level: 2,
                    start_ms,
                    duration_s: Some(60),
                    valid_from_ms: Some(1_893_456_000_000),
                    valid_to_ms: Some(1_924_992_000_000),
                    limit: Limit {
                        value: 16.5,
                        unit: ChargingRateUnitEnumType::W,
                    },
                });
                store
            };

            let h = handler_with::<V>(two_evses());
            let before = now_ms();
            install(&h, payload.clone());
            let after = now_ms();
            let stored = h.state.read().profiles.clone();
            assert!(
                (before..=after).any(|ms| expected(ms) == stored),
                "{stored:?}"
            );

            payload["chargingProfile"]["chargingSchedule"][0]["startSchedule"] =
                json!("2030-06-01T00:00:00Z");
            install(&h, payload);
            assert_eq!(h.state.read().profiles, expected(1_906_502_400_000));
        }
        check::<V2_0_1>();
        check::<V2_1>();
    }

    #[test]
    /// OC-R-261 — a `TxProfile` is rejected without a running transaction, with another
    /// transaction ID and for EVSE 0.
    fn ut_tx_profile_without_fitting_transaction_is_rejected() {
        fn check<V: Inbound>() {
            let with_tx = |evse, tx: &str| {
                let mut payload = set_profile(1, evse, "TxProfile", 0, 16.0);
                payload["chargingProfile"]["transactionId"] = json!(tx);
                payload
            };
            for (state, payload) in [
                (two_evses(), set_profile(1, 1, "TxProfile", 0, 16.0)),
                (live_two_evses(), with_tx(1, "tx-7")),
                (live_two_evses(), with_tx(0, "tx-1")),
            ] {
                let h = handler_with::<V>(state);
                assert_eq!(status(&h, "SetChargingProfile", payload), "Rejected");
                assert_eq!(h.state.read().profiles, ProfileStore::default());
            }
            let h = handler_with::<V>(live_two_evses());
            install(&h, with_tx(1, "tx-1"));
            assert_eq!(limits(&h, 1).tx, amps(16.0));
        }
        check::<V2_0_1>();
        check::<V2_1>();
    }

    #[test]
    /// OC-R-264 — clearing answers `Accepted` when it removed a profile, else `Unknown`.
    fn ut_clear_answers_accepted_or_unknown() {
        fn check<V: Inbound>() {
            let h = handler_with::<V>(two_evses());
            assert_eq!(clear(&h, json!({})), "Unknown");
            install(&h, set_profile(1, 1, "TxDefaultProfile", 0, 16.0));
            assert_eq!(clear(&h, json!({ "chargingProfileId": 9 })), "Unknown");
            assert_eq!(clear(&h, json!({ "chargingProfileId": 1 })), "Accepted");
        }
        check::<V2_0_1>();
        check::<V2_1>();
    }

    #[test]
    /// OC-R-068, OC-R-264 — only the profiles that match every given criterion are removed.
    fn ut_clear_matches_id_target_purpose_and_level() {
        fn check<V: Inbound>() {
            let all = [
                dated(set_profile(1, 1, "TxDefaultProfile", 0, 1.0)),
                dated(set_profile(2, 1, "TxDefaultProfile", 1, 2.0)),
                dated(set_profile(3, 1, "ChargingStationMaxProfile", 0, 3.0)),
                dated(set_profile(4, 2, "TxDefaultProfile", 0, 4.0)),
            ];
            let h = handler_with::<V>(two_evses());
            for payload in &all {
                install(&h, payload.clone());
            }
            let stored = |keep: &[usize]| {
                let payloads: Vec<_> = keep.iter().map(|i| all[*i].clone()).collect();
                store_of::<V>(&payloads)
            };

            let other_evse = json!({ "chargingProfileId": 1,
                "chargingProfileCriteria": { "evseId": 2 } });
            assert_eq!(clear(&h, other_evse), "Unknown");
            assert_eq!(h.state.read().profiles, stored(&[0, 1, 2, 3]));
            let every = json!({ "chargingProfileId": 1, "chargingProfileCriteria": {
                "evseId": 1, "chargingProfilePurpose": "TxDefaultProfile", "stackLevel": 0 } });
            assert_eq!(clear(&h, every), "Accepted");
            assert_eq!(h.state.read().profiles, stored(&[1, 2, 3]));
            let evse = json!({ "chargingProfileCriteria": { "evseId": 2 } });
            assert_eq!(clear(&h, evse), "Accepted");
            assert_eq!(h.state.read().profiles, stored(&[1, 2]));
            let max = json!({ "chargingProfileCriteria": {
                "chargingProfilePurpose": "ChargingStationMaxProfile" } });
            assert_eq!(clear(&h, max), "Accepted");
            assert_eq!(h.state.read().profiles, stored(&[1]));
            let level = json!({ "chargingProfileCriteria": { "stackLevel": 1 } });
            assert_eq!(clear(&h, level), "Accepted");
            assert_eq!(h.state.read().profiles, ProfileStore::default());
        }
        check::<V2_0_1>();
        check::<V2_1>();
    }

    #[test]
    /// OC-E-134 — clearing EVSE 0 keeps the profiles of single EVSEs.
    fn ut_clear_for_evse_zero_keeps_specific_profiles() {
        fn check<V: Inbound>() {
            let specific = dated(set_profile(2, 1, "TxDefaultProfile", 0, 16.0));
            let h = handler_with::<V>(two_evses());
            install(&h, set_profile(1, 0, "TxDefaultProfile", 0, 6.0));
            install(&h, specific.clone());
            let zero = json!({ "chargingProfileCriteria": { "evseId": 0 } });
            assert_eq!(clear(&h, zero), "Accepted");
            assert_eq!(limits(&h, 1).default, amps(16.0));
            assert_eq!(h.state.read().profiles, store_of::<V>(&[specific]));
        }
        check::<V2_0_1>();
        check::<V2_1>();
    }

    #[test]
    /// OC-E-069 — a 2.1 period without a limit is accepted and replaces nothing, not even the
    /// profile with its ID.
    fn ut_profile_without_limit_keeps_the_stored_one() {
        let stored = dated(set_profile(1, 1, "TxDefaultProfile", 0, 16.0));
        let h = handler_with::<V2_1>(two_evses());
        install(&h, stored.clone());
        let mut empty = set_profile(1, 1, "TxDefaultProfile", 0, 6.0);
        empty["chargingProfile"]["chargingSchedule"][0]["chargingSchedulePeriod"] =
            json!([{ "startPeriod": 0 }]);
        install(&h, empty);
        assert_eq!(limits(&h, 1).default, amps(16.0));
        assert_eq!(h.state.read().profiles, store_of::<V2_1>(&[stored]));
    }

    #[test]
    /// OC-E-071 — a clear request without any criterion removes every stored profile.
    fn ut_clear_without_criteria_removes_everything() {
        fn check<V: Inbound>() {
            let h = handler_with::<V>(live_two_evses());
            install(&h, set_profile(1, 1, "TxProfile", 0, 16.0));
            install(&h, set_profile(2, 2, "TxDefaultProfile", 0, 10.0));
            install(&h, set_profile(3, 0, "ChargingStationMaxProfile", 0, 32.0));
            assert_eq!(limits(&h, 1).max, amps(32.0));
            assert_eq!(clear(&h, json!({})), "Accepted");
            assert_eq!(h.state.read().profiles, ProfileStore::default());
        }
        check::<V2_0_1>();
        check::<V2_1>();
    }

    #[test]
    /// OC-E-133 — a `TxProfile` without a transaction ID belongs to the transaction of the first
    /// connector of the EVSE that has one.
    fn ut_tx_profile_without_transaction_id_uses_the_running_one() {
        fn check<V: Inbound>() {
            let mut s = two_evses();
            s.connectors.clear();
            s.add_connector(1, 1);
            s.add_connector(1, 2);
            s.connectors[0].transaction_id = Some("tx-a".into());
            s.connectors[1].transaction_id = Some("tx-b".into());
            let h = handler_with::<V>(s);
            install(&h, set_profile(1, 1, "TxProfile", 0, 16.0));
            drive::<V>(
                &h,
                "RequestStopTransaction",
                json!({ "transactionId": "tx-b" }),
            );
            assert_eq!(limits(&h, 1).tx, amps(16.0));
            drive::<V>(
                &h,
                "RequestStopTransaction",
                json!({ "transactionId": "tx-a" }),
            );
            assert_eq!(h.state.read().profiles, ProfileStore::default());
        }
        check::<V2_0_1>();
        check::<V2_1>();
    }

    #[test]
    /// OC-E-070 — a clear request with an unknown purpose does not decode in either version.
    fn ut_unknown_clear_purpose_does_not_decode() {
        let payload =
            json!({ "chargingProfileCriteria": { "chargingProfilePurpose": "Nonsense" } });
        assert!(V2_0_1::decode_call("ClearChargingProfile", payload.clone()).is_err());
        assert!(V2_1::decode_call("ClearChargingProfile", payload).is_err());
    }

    #[test]
    /// OC-R-064 — an inbound Call the simulator does not model is default-accepted, not rejected.
    fn ut_unmodeled_action_default_accepted() {
        let h = handler_with(CsState::default());
        let action = V2_0_1::decode_call(
            "GetBaseReport",
            json!({ "requestId": 1, "reportBase": "FullInventory" }),
        )
        .expect("action decodes");
        let (resp, ctx) = V2_0_1::respond(&h.state, &h.sender, &action, &mut Vec::new());
        assert!(resp.is_ok());
        assert_eq!(ctx, "default-accepted");
    }

    // --- 2.1 parity: the same generic shell, driven with `V2_1` typed actions/responses, exercising
    // the 2.1 typed `respond` impl against the 2.1 `rust_ocpp` types. ---

    #[test]
    /// OC-R-065 — the 2.1 binding answers a configuration read from the shared store.
    fn ut_v21_get_variables_reports_known_and_unknown() {
        let h = handler_with(CsState::default());
        let (json, _) = responded::<V2_1>(
            &h,
            "GetVariables",
            json!({
                "getVariableData": [
                    { "attributeType": "Actual", "component": { "name": "OCPPCommCtrlr" }, "variable": { "name": "OCPPCommCtrlr.HeartbeatInterval" } },
                    { "component": { "name": "X" }, "variable": { "name": "NoSuchKey" } },
                ]
            }),
        );
        let results = json["getVariableResult"].as_array().unwrap();
        assert_eq!(results[0]["attributeStatus"], "Accepted");
        assert_eq!(results[0]["attributeValue"], "300");
        assert_eq!(results[0]["attributeType"], "Actual");
        assert_eq!(results[1]["attributeStatus"], "UnknownVariable");
        assert!(results[1].get("attributeValue").is_none());
    }

    #[test]
    /// OC-R-066 — the 2.1 binding writes/rejects/creates configuration keys.
    fn ut_v21_set_variables_update_reject_and_create() {
        let h = handler_with(CsState::default());
        let (json, _) = responded::<V2_1>(
            &h,
            "SetVariables",
            json!({
                "setVariableData": [
                    { "attributeValue": "77", "component": { "name": "c" }, "variable": { "name": "OCPPCommCtrlr.HeartbeatInterval" } },
                    { "attributeValue": "x", "component": { "name": "c" }, "variable": { "name": "EVSE.AvailabilityState" } },
                    { "attributeValue": "v", "component": { "name": "c" }, "variable": { "name": "BrandNewKey" } },
                ]
            }),
        );
        let r = json["setVariableResult"].as_array().unwrap();
        assert_eq!(r[0]["attributeStatus"], "Accepted");
        assert_eq!(r[1]["attributeStatus"], "Rejected");
        assert_eq!(r[2]["attributeStatus"], "Accepted");
        assert!(h.state.read().config.iter().any(|c| c.key == "BrandNewKey"));
    }

    #[test]
    /// OC-R-071 — the 2.1 binding resets every connector.
    fn ut_v21_reset_returns_all_connectors_available() {
        let mut s = two_evses();
        s.connectors[0].status = "Charging".to_string();
        s.connectors[0].transaction_id = Some("tx".into());
        s.connectors[0].session_energy = 5.0;
        let h = handler_with(s);
        let (json, _) = responded::<V2_1>(&h, "Reset", json!({ "type": "Immediate" }));
        assert_eq!(json["status"], "Accepted");
        let st = h.state.read();
        assert!(st.connectors.iter().all(|c| c.status == "Available"));
        assert!(st.connectors.iter().all(|c| c.transaction_id.is_none()));
        assert_eq!(st.connectors[0].session_energy, 0.0);
    }

    #[test]
    /// OC-R-067 — the 2.1 binding rejects a charging profile above the configured max stack level.
    fn ut_v21_set_charging_profile_rejects_excess_stack_level() {
        let h = handler_with(two_evses());
        let (json, ctx) = responded::<V2_1>(
            &h,
            "SetChargingProfile",
            json!({
                "evseId": 1,
                "chargingProfile": {
                    "id": 1, "stackLevel": 99, "chargingProfilePurpose": "TxProfile",
                    "chargingProfileKind": "Absolute",
                    "chargingSchedule": [{ "id": 1, "chargingRateUnit": "A",
                        "chargingSchedulePeriod": [{ "startPeriod": 0, "limit": 16.0 }] }]
                }
            }),
        );
        assert_eq!(json["status"], "Rejected");
        assert!(ctx.contains("stackLevel"));
    }

    // --- OC-R-070 / OC-R-122: 2.1 remote-start is visible to the CSMS -------------------------

    /// CSMS handler answering `TransactionEvent`/`StatusNotification` (2.1), recording the ordered
    /// list of Call names it receives into `calls` and notifying `notify` once it sees
    /// `StatusNotification`.
    struct RecordingCsms21 {
        calls: Arc<parking_lot::Mutex<Vec<String>>>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl ferrowl_ocpp::csms::CsmsActionHandler<V2_1> for RecordingCsms21 {
        async fn handle_call(
            &self,
            _conn: ferrowl_ocpp::csms::ConnectionId,
            action: ferrowl_ocpp::Action21,
        ) -> Result<ferrowl_ocpp::Response21, CallError> {
            use ferrowl_ocpp::{Action21, Response21};
            let name = match &action {
                Action21::TransactionEvent(_) => "TransactionEvent",
                Action21::StatusNotification(_) => "StatusNotification",
                _ => "Other",
            };
            self.calls.lock().push(name.to_string());
            if name == "StatusNotification" {
                self.notify.notify_one();
            }
            match action {
                Action21::TransactionEvent(_) => Ok(Response21::TransactionEvent(
                    serde_json::from_value(json!({})).unwrap(),
                )),
                Action21::StatusNotification(_) => Ok(Response21::StatusNotification(
                    serde_json::from_value(json!({})).unwrap(),
                )),
                _ => Err(CallError::new(CallErrorCode::NotImplemented, "unsupported")),
            }
        }
    }

    /// Spawn a 2.1 CSMS server on an OS-assigned port, recording Calls into `calls`/`notify`.
    async fn start_server_21(
        calls: Arc<parking_lot::Mutex<Vec<String>>>,
        notify: Arc<tokio::sync::Notify>,
    ) -> ferrowl_ocpp::csms::Server<V2_1> {
        ferrowl_ocpp::csms::ServerBuilder::<V2_1>::new(
            ferrowl_ocpp::csms::Config {
                host: "127.0.0.1".to_owned(),
                port: 0,
                timeout_ms: 2000,
                reconnect: true,
                basic_auth: None,
                tls: Default::default(),
            },
            ferrowl_ocpp::new_self_signed_cache(),
        )
        .spawn(RecordingCsms21 { calls, notify }, sink())
        .await
        .expect("server failed to bind")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-070, OC-R-136 — the 2.1 binding sends a real `TransactionEvent(Started)` to the CSMS and mints a
    /// transaction; a remote stop clears it.
    /// OC-R-122 — the `TransactionEvent` is followed by a coupled `StatusNotification`.
    /// The connector status is `"Occupied"`; `ConnectorStatusEnumType` has no `"Charging"`
    /// variant.
    async fn ut_v21_request_start_then_stop_transaction() {
        let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let server = start_server_21(calls.clone(), notify.clone()).await;
        let state = Arc::new(RwLock::new(two_evses()));
        let mut client = connected_client(
            &server,
            crate::module::ocpp::config::session::OcppVersion::V2_1,
            state.clone(),
        )
        .await;

        let conn = wait_until(
            "CS connection",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.registry().connection_ids().first().copied(),
        )
        .await;
        let remote_start = ferrowl_ocpp::Action21::RequestStartTransaction(Box::new(
            serde_json::from_value(
                json!({ "remoteStartId": 5, "idToken": id_token("T"), "evseId": 1 }),
            )
            .unwrap(),
        ));
        let resp = server
            .call(conn, remote_start)
            .await
            .expect("remote start call failed");
        assert!(matches!(
            resp,
            ferrowl_ocpp::Response21::RequestStartTransaction(_)
        ));

        tokio::time::timeout(std::time::Duration::from_secs(5), notify.notified())
            .await
            .expect("StatusNotification never sent");
        assert_eq!(
            *calls.lock(),
            vec![
                "TransactionEvent".to_string(),
                "StatusNotification".to_string()
            ],
        );
        let tx = {
            let st = state.read();
            let c = st.connector_by_evse(1).unwrap();
            assert_eq!(c.status, "Occupied");
            c.transaction_id.clone().expect("transaction assigned")
        };

        drive(
            &handler_with_state::<V2_1>(state.clone()),
            "RequestStopTransaction",
            json!({ "transactionId": tx }),
        );
        {
            let st = state.read();
            assert!(st.connector_by_evse(1).unwrap().transaction_id.is_none());
        }

        client.stop().await.expect("client stop");
        server.terminate().await.expect("server terminate");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-070 — a remote start with no `evseId` targets the first connector (2.1).
    async fn ut_v21_request_start_with_no_target_uses_first_connector() {
        let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let server = start_server_21(calls.clone(), notify.clone()).await;
        let state = Arc::new(RwLock::new(two_evses()));
        let mut client = connected_client(
            &server,
            crate::module::ocpp::config::session::OcppVersion::V2_1,
            state.clone(),
        )
        .await;

        let conn = wait_until(
            "CS connection",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.registry().connection_ids().first().copied(),
        )
        .await;
        let remote_start = ferrowl_ocpp::Action21::RequestStartTransaction(Box::new(
            serde_json::from_value(json!({ "remoteStartId": 5, "idToken": id_token("T") }))
                .unwrap(),
        ));
        let resp = server
            .call(conn, remote_start)
            .await
            .expect("remote start call failed");
        assert!(matches!(
            resp,
            ferrowl_ocpp::Response21::RequestStartTransaction(_)
        ));

        tokio::time::timeout(std::time::Duration::from_secs(5), notify.notified())
            .await
            .expect("StatusNotification never sent");
        {
            let st = state.read();
            assert_eq!(st.connector_by_evse(1).unwrap().status, "Occupied");
            assert!(st.connector_by_evse(1).unwrap().transaction_id.is_some());
            assert_eq!(st.connector_by_evse(2).unwrap().status, "Available");
        }

        client.stop().await.expect("client stop");
        server.terminate().await.expect("server terminate");
    }

    /// CSMS handler that rejects `TransactionEvent` (simulating a send failure), recording it and
    /// notifying immediately.
    struct FailingStartCsms21 {
        calls: Arc<parking_lot::Mutex<Vec<String>>>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl ferrowl_ocpp::csms::CsmsActionHandler<V2_1> for FailingStartCsms21 {
        async fn handle_call(
            &self,
            _conn: ferrowl_ocpp::csms::ConnectionId,
            action: ferrowl_ocpp::Action21,
        ) -> Result<ferrowl_ocpp::Response21, CallError> {
            if let ferrowl_ocpp::Action21::TransactionEvent(_) = &action {
                self.calls.lock().push("TransactionEvent".to_string());
                self.notify.notify_one();
            }
            Err(CallError::new(CallErrorCode::InternalError, "refused"))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-070 — when the CSMS rejects the resulting `TransactionEvent` (2.1), the optimistic
    /// `started_tx` state is rolled back.
    async fn ut_v21_request_start_send_failure_does_not_leave_stale_transaction() {
        let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let server = ferrowl_ocpp::csms::ServerBuilder::<V2_1>::new(
            ferrowl_ocpp::csms::Config {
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
            FailingStartCsms21 {
                calls: calls.clone(),
                notify: notify.clone(),
            },
            sink(),
        )
        .await
        .expect("server failed to bind");
        let state = Arc::new(RwLock::new(two_evses()));
        let mut client = connected_client(
            &server,
            crate::module::ocpp::config::session::OcppVersion::V2_1,
            state.clone(),
        )
        .await;

        let conn = wait_until(
            "CS connection",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.registry().connection_ids().first().copied(),
        )
        .await;
        let remote_start = ferrowl_ocpp::Action21::RequestStartTransaction(Box::new(
            serde_json::from_value(
                json!({ "remoteStartId": 5, "idToken": id_token("T"), "evseId": 1 }),
            )
            .unwrap(),
        ));
        let resp = server
            .call(conn, remote_start)
            .await
            .expect("remote start call failed");
        assert!(matches!(
            resp,
            ferrowl_ocpp::Response21::RequestStartTransaction(_)
        ));

        tokio::time::timeout(std::time::Duration::from_secs(5), notify.notified())
            .await
            .expect("TransactionEvent attempt never observed");
        assert_eq!(*calls.lock(), vec!["TransactionEvent".to_string()]);

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        {
            let st = state.read();
            let c = st.connector_by_evse(1).unwrap();
            assert!(c.transaction_id.is_none());
            assert_eq!(c.status, "Available");
        }

        client.stop().await.expect("client stop");
        server.terminate().await.expect("server terminate");
    }

    #[test]
    /// OC-R-064 — the 2.1 binding default-accepts an unmodeled inbound Call.
    fn ut_v21_unmodeled_action_default_accepted() {
        let h = handler_with(CsState::default());
        let action = V2_1::decode_call(
            "GetBaseReport",
            json!({ "requestId": 1, "reportBase": "FullInventory" }),
        )
        .expect("action decodes");
        let (resp, ctx) = V2_1::respond(&h.state, &h.sender, &action, &mut Vec::new());
        assert!(resp.is_ok());
        assert_eq!(ctx, "default-accepted");
    }

    /// Connectors on EVSE 1, 2 and 3 reading 12.5, 7 and 3 kWh. Each named EVSE holds the
    /// transaction `tx-<evse>` with a transaction-scoped limit.
    fn three_evses(live: &[i64]) -> CsState {
        let mut s = two_evses();
        s.add_connector(3, 3);
        for c in &mut s.connectors {
            c.total_energy = [12.5, 7.0, 3.0][(c.evse_id - 1) as usize];
            c.session_energy = 1.5;
            c.status = "Occupied".to_string();
            c.charging_state = ChargingState::Charging;
            c.seq_no = 3;
            if live.contains(&c.evse_id) {
                c.transaction_id = Some(format!("tx-{}", c.evse_id));
                s.profiles.install(ChargingProfile {
                    id: c.evse_id,
                    assignment: Assignment::Tx {
                        id: c.evse_id,
                        transaction: format!("tx-{}", c.evse_id),
                    },
                    stack_level: 0,
                    start_ms: 0,
                    duration_s: None,
                    valid_from_ms: None,
                    valid_to_ms: None,
                    limit: Limit {
                        value: 16.0,
                        unit: ChargingRateUnitEnumType::A,
                    },
                });
            }
        }
        s
    }

    /// Drive `name` through `respond` and return each stop report as connector, scope and payload.
    fn reports<V: Inbound>(
        h: &CsStateHandler<V>,
        name: &str,
        payload: serde_json::Value,
    ) -> Vec<(i64, Scope, serde_json::Value)> {
        let action = V::decode_call(name, payload).expect("action decodes");
        let mut stops = Vec::new();
        assert!(
            V::respond(&h.state, &h.sender, &action, &mut stops)
                .0
                .is_ok(),
            "{name} rejected"
        );
        stops
            .into_iter()
            .map(|item| {
                let AfterAnswer::Stop(r) = item else {
                    panic!("expected a stop report");
                };
                assert_eq!(V::action_name(&r.stop), "TransactionEvent");
                let payload = V::encode_action(&r.stop).expect("stop encodes");
                (r.connector_id, r.scope, payload)
            })
            .collect()
    }

    /// The `sampledValue` the connector on `evse` reads now, decoded into `V`'s meter value type.
    fn sampled<V: Inbound>(state: &RwLock<CsState>, evse: i64) -> serde_json::Value {
        let meter_value = state
            .read()
            .connector_by_evse(evse)
            .expect("connector exists")
            .meter_value_json();
        let event = V::decode_call(
            "TransactionEvent",
            json!({
                "eventType": "Updated", "timestamp": "2026-01-01T00:00:00Z",
                "triggerReason": "MeterValuePeriodic", "seqNo": 0,
                "transactionInfo": { "transactionId": "x" }, "meterValue": meter_value,
            }),
        )
        .expect("meter values decode");
        V::encode_action(&event).expect("event encodes")["meterValue"][0]["sampledValue"].clone()
    }

    /// Assert the wire fields of the `Ended` event that ends the transaction of `evse`.
    fn assert_ended(
        payload: &serde_json::Value,
        evse: i64,
        (trigger, stopped): (&str, &str),
        meter: &serde_json::Value,
    ) {
        assert_eq!(payload["eventType"], "Ended");
        assert_eq!(payload["triggerReason"], trigger);
        assert_eq!(payload["seqNo"], 3);
        let info = &payload["transactionInfo"];
        assert_eq!(info["transactionId"], format!("tx-{evse}"));
        assert_eq!(info["stoppedReason"], stopped);
        assert_eq!(info["chargingState"], "Idle");
        assert_eq!(&payload["meterValue"][0]["sampledValue"], meter);
        assert!(payload.get("idToken").is_none(), "{payload}");
    }

    #[test]
    /// OC-R-206, OC-R-210, OC-R-213, OC-R-214, OC-R-217, OC-R-218 — a remote stop reports the
    /// ended transaction with its ID, reasons, meter reading, `Idle` and no ID token.
    fn ut_remote_stop_reports_ended() {
        fn check<V: Inbound>() {
            let h = handler_with::<V>(three_evses(&[1]));
            let meter = sampled::<V>(&h.state, 1);
            let stops = reports(
                &h,
                "RequestStopTransaction",
                json!({ "transactionId": "tx-1" }),
            );
            assert_eq!(stops.len(), 1);
            assert_eq!((stops[0].0, stops[0].1), (1, Scope::evse(1, None)));
            assert_ended(&stops[0].2, 1, ("RemoteStop", "Remote"), &meter);
        }
        check::<V2_0_1>();
        check::<V2_1>();
    }

    #[test]
    /// OC-R-071, OC-R-072, OC-R-206, OC-R-211, OC-R-213, OC-R-214, OC-R-217, OC-R-218, OC-E-104 —
    /// a reset of the whole station reports each live transaction with the meter reading from
    /// before the reset, reports nothing for an idle connector and resets every connector.
    fn ut_reset_reports_ended_per_transaction() {
        fn check<V: Inbound>(request: serde_json::Value) {
            let h = handler_with::<V>(three_evses(&[1, 2]));
            let meters = [sampled::<V>(&h.state, 1), sampled::<V>(&h.state, 2)];
            let stops = reports(&h, "Reset", request);
            assert_eq!(stops.len(), 2);
            for (i, evse) in [1, 2].into_iter().enumerate() {
                assert_eq!((stops[i].0, stops[i].1), (evse, Scope::evse(evse, None)));
                assert_ended(
                    &stops[i].2,
                    evse,
                    ("ResetCommand", "ImmediateReset"),
                    &meters[i],
                );
            }
            for c in &h.state.read().connectors {
                assert_eq!(c.status, "Available");
                assert_eq!(c.session_energy, 0.0);
                assert_eq!(c.transaction_id, None);
            }
            assert_eq!(h.state.read().profiles, ProfileStore::default());
        }
        for request in [
            json!({ "type": "Immediate" }),
            json!({ "type": "Immediate", "evseId": 0 }),
        ] {
            check::<V2_0_1>(request.clone());
            check::<V2_1>(request);
        }
    }

    #[test]
    /// OC-R-071, OC-R-208 — a reset naming one EVSE leaves the other EVSEs as they are.
    fn ut_reset_of_one_evse_leaves_the_others() {
        fn check<V: Inbound>() {
            let h = handler_with::<V>(three_evses(&[1, 2]));
            let stops = reports(&h, "Reset", json!({ "type": "Immediate", "evseId": 1 }));
            assert_eq!(stops.len(), 1);
            assert_eq!(stops[0].0, 1);
            let st = h.state.read();
            let reset = st.connector_by_evse(1).unwrap();
            assert_eq!(reset.status, "Available");
            assert_eq!(reset.charging_state, ChargingState::Idle);
            let other = st.connector_by_evse(2).unwrap();
            assert_eq!(other.transaction_id.as_deref(), Some("tx-2"));
            assert_eq!(other.status, "Occupied");
            assert_eq!(other.session_energy, 1.5);
            assert_eq!(other.charging_state, ChargingState::Charging);
            assert_eq!(st.limits(other, now_ms()).tx, amps(16.0));
        }
        check::<V2_0_1>();
        check::<V2_1>();
    }

    #[test]
    /// OC-E-103 — `OnIdle` and `ImmediateAndResume` end and report a transaction as `Immediate`
    /// does.
    fn ut_reset_type_does_not_matter() {
        fn report<V: Inbound>(kind: &str) -> serde_json::Value {
            let h = handler_with::<V>(three_evses(&[1]));
            let mut stops = reports(&h, "Reset", json!({ "type": kind }));
            assert_eq!(stops.len(), 1, "{kind}");
            let mut payload = stops.remove(0).2;
            payload["timestamp"].take();
            payload["meterValue"][0]["timestamp"].take();
            assert_eq!(h.state.read().connectors[0].transaction_id, None);
            payload
        }
        assert_eq!(report::<V2_0_1>("OnIdle"), report::<V2_0_1>("Immediate"));
        assert_eq!(report::<V2_1>("OnIdle"), report::<V2_1>("Immediate"));
        assert_eq!(
            report::<V2_1>("ImmediateAndResume"),
            report::<V2_1>("Immediate")
        );
    }

    #[test]
    /// OC-E-102 — the stop report and its status use the connector that held the transaction, not
    /// the EVSE's first one.
    fn ut_stop_uses_the_connector_that_held_the_transaction() {
        fn check<V: Inbound + ClientVersion<Cs = CsState>>() {
            let mut s = CsState::default();
            s.connectors.clear();
            s.add_connector(1, 1);
            s.add_connector(1, 2);
            for c in &mut s.connectors {
                c.charging_state = ChargingState::Charging;
            }
            s.connectors[1].transaction_id = Some("tx-1".to_string());
            let h = handler_with::<V>(s);
            let stops = reports(
                &h,
                "RequestStopTransaction",
                json!({ "transactionId": "tx-1" }),
            );
            assert_eq!(stops.len(), 1);
            assert_eq!(stops[0].0, 2);
            assert_eq!(stops[0].2["transactionInfo"]["chargingState"], "Idle");
            let st = h.state.read();
            assert_eq!(st.connectors[0].charging_state, ChargingState::Charging);
            let status = V::connector_status_payload(&st, stops[0].0).expect("connector exists");
            assert_eq!(status["connectorId"], 2);
        }
        check::<V2_0_1>();
        check::<V2_1>();
    }

    #[tokio::test]
    /// OC-R-063 — a reset naming an unknown EVSE is rejected and changes and reports nothing.
    async fn ut_reset_of_unknown_evse_changes_nothing() {
        async fn check<V: Inbound + ClientVersion<Cs = CsState>>() {
            let h = handler_with::<V>(three_evses(&[1, 2]));
            let action = V::decode_call("Reset", json!({ "type": "Immediate", "evseId": 9 }))
                .expect("action decodes");
            let (answer, follow_up) = h.handle_call_with_follow_up(action).await;
            assert_eq!(
                answer.err().map(|e| e.code),
                Some(CallErrorCode::PropertyConstraintViolation)
            );
            assert!(follow_up.is_none());
            let st = h.state.read();
            assert!(st.connector_by_evse(1).unwrap().transaction_id.is_some());
            assert!(st.connector_by_evse(2).unwrap().transaction_id.is_some());
        }
        check::<V2_0_1>().await;
        check::<V2_1>().await;
    }

    /// Start a recording CSMS and a client over `state`, send it `name`, and wait for `expected`
    /// Calls from it. Returns the encoded answer and the Calls.
    async fn calls_after<V: Inbound + ClientVersion<Cs = CsState>>(
        version: crate::module::ocpp::config::session::OcppVersion,
        state: CsState,
        name: &str,
        payload: serde_json::Value,
        expected: usize,
    ) -> (serde_json::Value, Vec<(String, serde_json::Value)>)
    where
        V::Action: Clone,
    {
        let calls = Calls::default();
        let server = start_csms::<V>(calls.clone(), Fault::None).await;
        let mut client = connected_client(&server, version, Arc::new(RwLock::new(state))).await;
        let conn = wait_until(
            "CS connection",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || server.registry().connection_ids().first().copied(),
        )
        .await;
        let action = V::decode_call(name, payload).expect("action decodes");
        let response = server.call(conn, action).await.expect("call failed");
        wait_until(
            "the client's Calls",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_secs(10),
            || (calls.lock().len() >= expected).then_some(()),
        )
        .await;
        // Lets a surplus Call arrive before the assertions.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let seen = calls.lock().clone();
        client.stop().await.expect("client stop");
        server.terminate().await.expect("server terminate");
        (V::encode_response(&response).expect("encodes"), seen)
    }

    fn assert_event(call: &(String, serde_json::Value), evse: i64, stopped: &str) {
        assert_eq!(call.0, "TransactionEvent");
        assert_eq!(call.1["eventType"], "Ended");
        assert_eq!(
            call.1["transactionInfo"]["transactionId"],
            format!("tx-{evse}")
        );
        assert_eq!(call.1["transactionInfo"]["stoppedReason"], stopped);
        assert_eq!(call.1["transactionInfo"]["chargingState"], "Idle");
    }

    fn assert_available(call: &(String, serde_json::Value), evse: i64) {
        assert_eq!(call.0, "StatusNotification");
        assert_eq!(call.1["evseId"], evse);
        assert_eq!(call.1["connectorId"], evse);
        assert_eq!(call.1["connectorStatus"], "Available");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-206, OC-R-210, OC-R-213, OC-R-215 — the CSMS receives the `Ended` event of a remote
    /// stop, then the connector's `StatusNotification`.
    async fn it_remote_stop_is_reported_to_the_csms() {
        async fn check<V: Inbound + ClientVersion<Cs = CsState>>(
            version: crate::module::ocpp::config::session::OcppVersion,
        ) where
            V::Action: Clone,
        {
            let (response, calls) = calls_after::<V>(
                version,
                three_evses(&[1]),
                "RequestStopTransaction",
                json!({ "transactionId": "tx-1" }),
                2,
            )
            .await;
            assert_eq!(response["status"], "Accepted");
            assert_eq!(calls.len(), 2, "{calls:?}");
            assert_event(&calls[0], 1, "Remote");
            assert_available(&calls[1], 1);
        }
        use crate::module::ocpp::config::session::OcppVersion;
        check::<V2_0_1>(OcppVersion::V2_0_1).await;
        check::<V2_1>(OcppVersion::V2_1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-071, OC-R-206, OC-R-211, OC-R-213, OC-R-215 — a reset naming one EVSE reports that
    /// EVSE's transaction only.
    async fn it_reset_of_one_evse_is_reported_to_the_csms() {
        async fn check<V: Inbound + ClientVersion<Cs = CsState>>(
            version: crate::module::ocpp::config::session::OcppVersion,
        ) where
            V::Action: Clone,
        {
            let (_, calls) = calls_after::<V>(
                version,
                three_evses(&[1, 2]),
                "Reset",
                json!({ "type": "Immediate", "evseId": 2 }),
                2,
            )
            .await;
            assert_eq!(calls.len(), 2, "{calls:?}");
            assert_event(&calls[0], 2, "ImmediateReset");
            assert_available(&calls[1], 2);
        }
        use crate::module::ocpp::config::session::OcppVersion;
        check::<V2_0_1>(OcppVersion::V2_0_1).await;
        check::<V2_1>(OcppVersion::V2_1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-206, OC-R-211, OC-R-213, OC-R-215 — a reset reports each live transaction followed by
    /// its connector's `StatusNotification`.
    async fn it_reset_is_reported_per_transaction() {
        async fn check<V: Inbound + ClientVersion<Cs = CsState>>(
            version: crate::module::ocpp::config::session::OcppVersion,
        ) where
            V::Action: Clone,
        {
            let (_, calls) = calls_after::<V>(
                version,
                three_evses(&[1, 2]),
                "Reset",
                json!({ "type": "Immediate" }),
                4,
            )
            .await;
            assert_eq!(calls.len(), 4, "{calls:?}");
            assert_event(&calls[0], 1, "ImmediateReset");
            assert_available(&calls[1], 1);
            assert_event(&calls[2], 2, "ImmediateReset");
            assert_available(&calls[3], 2);
        }
        use crate::module::ocpp::config::session::OcppVersion;
        check::<V2_0_1>(OcppVersion::V2_0_1).await;
        check::<V2_1>(OcppVersion::V2_1).await;
    }

    #[test]
    /// OC-R-072, OC-R-263 — a reset keeps the profiles that are not scoped to a transaction.
    fn ut_reset_keeps_other_profiles() {
        let mut s = two_evses();
        s.connectors[0].transaction_id = Some("tx".into());
        let profile = |id, assignment| ChargingProfile {
            id,
            assignment,
            stack_level: 0,
            start_ms: 0,
            duration_s: None,
            valid_from_ms: None,
            valid_to_ms: None,
            limit: Limit {
                value: 16.0,
                unit: ChargingRateUnitEnumType::A,
            },
        };
        let default = profile(
            2,
            Assignment::General {
                purpose: ChargingProfilePurposeEnumType::TxDefaultProfile,
                id: 1,
            },
        );
        s.profiles.install(profile(
            1,
            Assignment::Tx {
                id: 1,
                transaction: "tx".into(),
            },
        ));
        s.profiles.install(default.clone());
        let h = handler_with(s);
        responded::<V2_0_1>(&h, "Reset", json!({ "type": "Immediate" }));
        let mut expected = ProfileStore::default();
        expected.install(default);
        assert_eq!(h.state.read().profiles, expected);
    }

    /// The answered status and the messages to send after it.
    fn trigger_answer<V: Inbound>(
        state: CsState,
        payload: serde_json::Value,
    ) -> (String, Vec<TriggeredMessage>) {
        let h = handler_with::<V>(state);
        let action = V::decode_call("TriggerMessage", payload).expect("action decodes");
        let mut after = Vec::new();
        let response = V::respond(&h.state, &h.sender, &action, &mut after)
            .0
            .expect("answered");
        let response = V::encode_response(&response).expect("response encodes");
        let messages = after
            .into_iter()
            .map(|item| {
                let AfterAnswer::Trigger(message) = item else {
                    panic!("expected a triggered message");
                };
                message
            })
            .collect();
        (
            response["status"].as_str().expect("status").to_string(),
            messages,
        )
    }

    /// `three_evses` with the transactions of `live` accepted by the CSMS.
    fn three_confirmed(live: &[i64]) -> CsState {
        let mut s = three_evses(live);
        for c in &mut s.connectors {
            c.tx_confirmed = c.transaction_id.is_some();
        }
        s
    }

    fn requested(message: &str) -> serde_json::Value {
        json!({ "requestedMessage": message })
    }

    #[test]
    /// OC-R-236, OC-R-237, OC-R-242, OC-R-243, OC-E-118, OC-E-119, OC-E-124 — which triggers a 2.x
    /// station accepts, rejects and does not implement.
    fn ut_trigger_answers() {
        fn check<V: Inbound>(unsupported: &[&str]) {
            for message in [
                "BootNotification",
                "Heartbeat",
                "MeterValues",
                "StatusNotification",
                "TransactionEvent",
            ] {
                let (status, _) = trigger_answer::<V>(three_confirmed(&[1]), requested(message));
                assert_eq!(status, "Accepted", "{message}");
            }

            let rejected = ("Rejected".to_string(), Vec::new());
            for live in [&[][..], &[1][..]] {
                // `three_evses` leaves a transaction unconfirmed.
                assert_eq!(
                    trigger_answer::<V>(three_evses(live), requested("TransactionEvent")),
                    rejected,
                    "{live:?}"
                );
            }
            for message in ["MeterValues", "StatusNotification", "TransactionEvent"] {
                let payload = json!({
                    "requestedMessage": message, "evse": { "id": 1, "connectorId": 9 }
                });
                assert_eq!(
                    trigger_answer::<V>(three_confirmed(&[1]), payload),
                    rejected,
                    "{message}"
                );
            }
            for message in ["MeterValues", "StatusNotification"] {
                let mut empty = CsState::default();
                empty.connectors.clear();
                assert_eq!(
                    trigger_answer::<V>(empty, requested(message)),
                    rejected,
                    "{message}"
                );
            }
            for message in unsupported {
                assert_eq!(
                    trigger_answer::<V>(three_evses(&[]), requested(message)),
                    ("NotImplemented".to_string(), Vec::new()),
                    "{message}"
                );
            }
        }
        check::<V2_0_1>(&["FirmwareStatusNotification"]);
        check::<V2_1>(&["FirmwareStatusNotification", "CustomTrigger"]);
    }

    #[tokio::test]
    /// OC-R-063, OC-E-119 — a trigger naming an unknown EVSE is a CallError and nothing follows.
    async fn ut_trigger_for_an_unknown_evse() {
        async fn check<V: Inbound + ClientVersion<Cs = CsState>>() {
            let h = handler_with::<V>(three_evses(&[]));
            let action = V::decode_call(
                "TriggerMessage",
                json!({ "requestedMessage": "MeterValues", "evse": { "id": 9 } }),
            )
            .expect("action decodes");
            let (answer, follow_up) = h.handle_call_with_follow_up(action).await;
            assert_eq!(
                answer.err().map(|e| e.code),
                Some(CallErrorCode::PropertyConstraintViolation)
            );
            assert!(follow_up.is_none());
        }
        check::<V2_0_1>().await;
        check::<V2_1>().await;
    }

    #[tokio::test]
    /// OC-E-122 — the event of a transaction that ended after the answer is skipped.
    async fn ut_event_of_an_ended_transaction_is_skipped() {
        async fn check<V: Inbound + ClientVersion<Cs = CsState>>() {
            let state = Arc::new(RwLock::new(three_confirmed(&[1])));
            let h = handler_with_state::<V>(state.clone());
            let action = V::decode_call("TriggerMessage", requested("TransactionEvent"))
                .expect("action decodes");
            let (answer, follow_up) = h.handle_call_with_follow_up(action).await;
            assert!(answer.is_ok());
            let follow_up = follow_up.expect("a follow-up for the transaction");
            {
                let mut s = state.write();
                let CsState {
                    connectors,
                    profiles,
                    ..
                } = &mut *s;
                let c = &mut connectors[0];
                c.end_tx(profiles);
                c.start_tx(profiles);
                c.tx_confirmed = true;
            }
            follow_up.await;
            assert!(
                h.messages
                    .read()
                    .await
                    .iter()
                    .all(|m| m.name != "TransactionEvent")
            );
        }
        check::<V2_0_1>().await;
        check::<V2_1>().await;
    }

    /// Sends a `TriggerMessage` over a real connection, returning the answered status and the
    /// Calls that follow.
    async fn triggered<V: Inbound + ClientVersion<Cs = CsState>>(
        version: crate::module::ocpp::config::session::OcppVersion,
        state: CsState,
        payload: serde_json::Value,
        expected: usize,
    ) -> (String, Vec<(String, serde_json::Value)>)
    where
        V::Action: Clone,
    {
        let (response, calls) =
            calls_after::<V>(version, state, "TriggerMessage", payload, expected).await;
        (
            response["status"].as_str().expect("status").to_string(),
            calls,
        )
    }

    /// One 2.x EVSE with the connectors 1 and 2.
    fn one_evse_two_connectors() -> CsState {
        let mut s = CsState::default();
        s.connectors.clear();
        s.add_connector(1, 1);
        s.add_connector(1, 2);
        s
    }

    fn assert_triggered_samples(meter_value: &serde_json::Value) {
        let samples = meter_value[0]["sampledValue"].as_array().expect("samples");
        assert!(!samples.is_empty());
        assert!(
            samples.iter().all(|s| s["context"] == "Trigger"),
            "{samples:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-230, OC-R-231, OC-R-242, OC-R-245 — a trigger for one connector's status sends that
    /// status and no other Call.
    async fn it_trigger_reports_one_connector() {
        async fn check<V: Inbound + ClientVersion<Cs = CsState>>(
            version: crate::module::ocpp::config::session::OcppVersion,
        ) where
            V::Action: Clone,
        {
            let mut state = one_evse_two_connectors();
            state.connectors[1].status = "Faulted".to_string();
            let (status, calls) = triggered::<V>(
                version,
                state,
                json!({
                    "requestedMessage": "StatusNotification",
                    "evse": { "id": 1, "connectorId": 2 }
                }),
                1,
            )
            .await;
            assert_eq!(status, "Accepted");
            assert_eq!(calls.len(), 1, "{calls:?}");
            assert_eq!(calls[0].0, "StatusNotification");
            assert_eq!(calls[0].1["evseId"], 1);
            assert_eq!(calls[0].1["connectorId"], 2);
            assert_eq!(calls[0].1["connectorStatus"], "Faulted");
        }
        use crate::module::ocpp::config::session::OcppVersion;
        check::<V2_0_1>(OcppVersion::V2_0_1).await;
        check::<V2_1>(OcppVersion::V2_1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-230, OC-R-232, OC-R-233, OC-R-238, OC-R-239, OC-R-242, OC-R-245 — a trigger naming no
    /// EVSE sends one `MeterValues` per connector in list order, without a transaction.
    async fn it_trigger_sends_meter_values_per_connector() {
        async fn check<V: Inbound + ClientVersion<Cs = CsState>>(
            version: crate::module::ocpp::config::session::OcppVersion,
        ) where
            V::Action: Clone,
        {
            let (status, calls) =
                triggered::<V>(version, two_evses(), requested("MeterValues"), 2).await;
            assert_eq!(status, "Accepted");
            assert_eq!(calls.len(), 2, "{calls:?}");
            for (call, evse) in calls.iter().zip([1, 2]) {
                assert_eq!(call.0, "MeterValues");
                assert_eq!(call.1["evseId"], evse);
                assert_triggered_samples(&call.1["meterValue"]);
            }
        }
        use crate::module::ocpp::config::session::OcppVersion;
        check::<V2_0_1>(OcppVersion::V2_0_1).await;
        check::<V2_1>(OcppVersion::V2_1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-232, OC-R-234, OC-R-235, OC-R-239, OC-R-240, OC-R-243, OC-R-244, OC-E-102 — the
    /// triggered event reports the transaction from the connector that holds it.
    async fn it_trigger_reports_the_transaction() {
        async fn check<V: Inbound + ClientVersion<Cs = CsState>>(
            version: crate::module::ocpp::config::session::OcppVersion,
        ) where
            V::Action: Clone,
        {
            for payload in [
                json!({ "requestedMessage": "TransactionEvent", "evse": { "id": 1 } }),
                requested("TransactionEvent"),
            ] {
                let mut state = one_evse_two_connectors();
                state.connectors[0].total_energy = 7.0;
                let c = &mut state.connectors[1];
                c.transaction_id = Some("tx-2".to_string());
                c.tx_confirmed = true;
                c.charging_state = ChargingState::Charging;
                c.seq_no = 3;
                c.total_energy = 42.0;
                let energy = c.meter_wh();

                let (status, calls) = triggered::<V>(version.clone(), state, payload, 1).await;

                assert_eq!(status, "Accepted");
                assert_eq!(calls.len(), 1, "{calls:?}");
                assert_eq!(calls[0].0, "TransactionEvent");
                let event = &calls[0].1;
                assert_eq!(event["eventType"], "Updated");
                assert_eq!(event["transactionInfo"]["transactionId"], "tx-2");
                assert_eq!(event["seqNo"], 3);
                assert_eq!(event["triggerReason"], "Trigger");
                assert_eq!(event["transactionInfo"]["chargingState"], "Charging");
                assert_triggered_samples(&event["meterValue"]);
                let register = event["meterValue"][0]["sampledValue"]
                    .as_array()
                    .expect("samples")
                    .iter()
                    .find(|s| s["measurand"] == "Energy.Active.Import.Register")
                    .expect("energy register");
                assert_eq!(register["value"].as_f64(), Some(energy as f64));
            }
        }
        use crate::module::ocpp::config::session::OcppVersion;
        check::<V2_0_1>(OcppVersion::V2_0_1).await;
        check::<V2_1>(OcppVersion::V2_1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-232, OC-R-234, OC-R-238, OC-R-243 — a trigger naming no EVSE sends one event per live
    /// transaction, in list order.
    async fn it_trigger_reports_every_transaction() {
        async fn check<V: Inbound + ClientVersion<Cs = CsState>>(
            version: crate::module::ocpp::config::session::OcppVersion,
        ) where
            V::Action: Clone,
        {
            let (status, calls) = triggered::<V>(
                version,
                three_confirmed(&[1, 2]),
                requested("TransactionEvent"),
                2,
            )
            .await;
            assert_eq!(status, "Accepted");
            let events: Vec<_> = calls
                .iter()
                .map(|(name, p)| {
                    (
                        name.as_str(),
                        p["eventType"].as_str(),
                        p["transactionInfo"]["transactionId"].as_str(),
                    )
                })
                .collect();
            assert_eq!(
                events,
                [
                    ("TransactionEvent", Some("Updated"), Some("tx-1")),
                    ("TransactionEvent", Some("Updated"), Some("tx-2")),
                ]
            );
        }
        use crate::module::ocpp::config::session::OcppVersion;
        check::<V2_0_1>(OcppVersion::V2_0_1).await;
        check::<V2_1>(OcppVersion::V2_1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-236 — without a transaction the trigger is rejected and no Call follows.
    async fn it_trigger_without_a_transaction_sends_nothing() {
        async fn check<V: Inbound + ClientVersion<Cs = CsState>>(
            version: crate::module::ocpp::config::session::OcppVersion,
        ) where
            V::Action: Clone,
        {
            let (status, calls) =
                triggered::<V>(version, three_evses(&[]), requested("TransactionEvent"), 0).await;
            assert_eq!(status, "Rejected");
            assert!(calls.is_empty(), "{calls:?}");
        }
        use crate::module::ocpp::config::session::OcppVersion;
        check::<V2_0_1>(OcppVersion::V2_0_1).await;
        check::<V2_1>(OcppVersion::V2_1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    /// OC-R-237 — an unsupported message is `NotImplemented` and no Call follows.
    async fn it_unsupported_trigger_sends_nothing() {
        async fn check<V: Inbound + ClientVersion<Cs = CsState>>(
            version: crate::module::ocpp::config::session::OcppVersion,
        ) where
            V::Action: Clone,
        {
            let (status, calls) = triggered::<V>(
                version,
                three_evses(&[]),
                requested("FirmwareStatusNotification"),
                0,
            )
            .await;
            assert_eq!(status, "NotImplemented");
            assert!(calls.is_empty(), "{calls:?}");
        }
        use crate::module::ocpp::config::session::OcppVersion;
        check::<V2_0_1>(OcppVersion::V2_0_1).await;
        check::<V2_1>(OcppVersion::V2_1).await;
    }
}
